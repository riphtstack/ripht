//! `ripht build`: compiles a custom PHP build from a static-php-cli `craft.yml`
//! and links a matching `ripht` worker executable.
//!
//! Validates `craft.yml`, checks for Rust/Cargo (meeting MSRV), C toolchain
//! (`xcrun` on macOS, `gcc` on Linux), Git, a supported static-php-cli
//! checkout, and at least 4 GiB of scratch disk space. Downloads the matching
//! Ripht Rust source archive, compiles PHP via `static_php_cli::SourceBuild`,
//! builds `ripht-cli` linked against the new PHP prefix, verifies the
//! assembled build tree, installs it into the local build store, and optionally
//! selects it when `--use` is passed.

use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use processkit::{
    CancellationToken, Command, JobRunner, Outcome, OutputBufferPolicy, ProcessRunner, StdioMode,
};
use ripht::advanced::extension::exit_by_signal;
use ripht::build::{BuildName, BuildSapi};
use ripht::config::PhpSelection;
use ripht::process::ObservedSignal;
use ripht_build::{BuildPublicationOutcome, BuildStore, BuildTree, RuntimeRecipe, static_php_cli};
use ripht_runtime_manifest::{PHP_PREFIX_ENV, PHP_VERSION_ENV, PhpRelease, php_version};
use tempfile::TempDir;

use super::{Session, StoreError, add::extract_release_source, download::source_archive};
use crate::build_args::BuildArgs;
use crate::bundled::{Validator, ensure_php_build};
use crate::locations::{home_problem, ripht_home};
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase, Source, printable};

const SPACE_BYTES: u128 = 4 * 1024 * 1024 * 1024;
const CRAFT_LIMIT: u64 = 256 * 1024;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

const STATIC_PHP_CLI_REPOSITORY: &str = "https://github.com/crazywhalecc/static-php-cli.git";

pub(crate) fn build(args: BuildArgs, config: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let session = Session::open(
        CommandName::Build,
        args.options.json,
        args.options.build_store.clone(),
        config,
        false,
    )?;
    session.build_php(args, config)
}

impl Session {
    fn build_php(&self, args: BuildArgs, config: Option<&Path>) -> Result<(), Box<dyn Error>> {
        let inputs = |problem| self.problem(Some(crate::problem::ProblemPhase::Inputs), problem);
        let target = static_php_cli::execution_target().map_err(|error| {
            inputs(
                Problem::reported(
                    CliProblemCode::UnsupportedPlatform,
                    "Ripht builds PHP on macOS and Linux with glibc.",
                )
                .debug(error),
            )
        })?;
        let craft = read_craft(&args.craft).map_err(|error| {
            inputs(Problem::io(
                CliProblemCode::CraftUnreadable,
                format!("Ripht could not read '{}'.", args.craft.display()),
                &error,
            ))
        })?;
        let craft = static_php_cli::import_craft(&craft, target).map_err(|error| {
            inputs(Problem::reported(
                CliProblemCode::CraftInvalid,
                format!("Check '{}'. {error}", args.craft.display()),
            ))
        })?;
        let name = self.parse_name(
            &args
                .name
                .clone()
                .unwrap_or_else(|| format!("custom-{}", craft.recipe.php_version())),
        )?;
        self.ensure_new_name(&name, craft.recipe.php_version())?;
        let cargo = find_program("cargo").ok_or_else(|| {
            inputs(Problem::reported(
                CliProblemCode::CargoMissing,
                format!(
                    "Install Rust {} or later to build PHP with Ripht.",
                    env!("CARGO_PKG_RUST_VERSION")
                ),
            ))
        })?;
        let tool = find_program(if cfg!(target_os = "macos") {
            "xcrun"
        } else {
            "gcc"
        })
        .ok_or_else(|| {
            inputs(Problem::reported(
                CliProblemCode::CompilerMissing,
                if cfg!(target_os = "macos") {
                    "Install the Xcode Command Line Tools."
                } else {
                    "Install GCC and the native build tools."
                },
            ))
        })?;
        if find_program("git").is_none() {
            return Err(inputs(Problem::reported(
                CliProblemCode::GitMissing,
                "Install Git to open the static-php-cli checkout.",
            )));
        }
        if args.select {
            self.ensure_project_selection()?;
        }
        let spc = match args.spc.as_deref() {
            Some(path) => path.to_path_buf(),
            None => match crate::spc::executable() {
                Ok(path) => path,
                Err(problem) if problem.code() == "spc_not_found" => {
                    return Err(inputs(source_problem(
                        &static_php_cli::SourceError::Checkout(PathBuf::from("spc")),
                        &build_arguments(&args, config),
                        None,
                    )));
                }
                Err(problem) => return Err(inputs(*problem)),
            },
        };
        let selected = crate::handoff::select_php(self.config.as_ref().expect("project session"))
            .map_err(|error| inputs(*error))?;
        let launcher = env::current_exe().map_err(|error| {
            inputs(Problem::io(
                CliProblemCode::PhpExecutableMissing,
                "Ripht could not find its running executable.",
                &error,
            ))
        })?;
        let interpreter = match &selected {
            PhpSelection::ExplicitBuiltin | PhpSelection::FallbackBuiltin => launcher,
            PhpSelection::Environment(lease)
            | PhpSelection::Project { build: lease, .. }
            | PhpSelection::GlobalDefault(lease) => lease.worker(),
        };

        let home = ripht_home().map_err(|error| inputs(home_problem(&error)))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| {
                inputs(Problem::io(
                    CliProblemCode::PhpBuildFailed,
                    "Ripht could not start the PHP build.",
                    &error,
                ))
            })?;
        runtime
            .block_on(ensure_cargo_version(&cargo))
            .map_err(|problem| inputs(*problem))?;
        let scratch = self.scratch(&home)?;
        let log = home
            .join("logs")
            .join(
                scratch
                    .path()
                    .file_name()
                    .expect("a build directory has a name"),
            )
            .with_extension("log");
        let source = runtime
            .block_on(static_php_cli::Source::prepare(&spc, scratch.path()))
            .map_err(|error| {
                let found = if matches!(error, static_php_cli::SourceError::Checkout(_))
                    && spc
                        .canonicalize()
                        .is_ok_and(|path| !path.ends_with("bin/spc"))
                {
                    crate::spc::installed_version(&spc)
                } else {
                    None
                };
                inputs(source_problem(
                    &error,
                    &build_arguments(&args, config),
                    found.as_deref(),
                ))
            })?;
        if !craft.added_sapis.is_empty() {
            let names = craft
                .added_sapis
                .iter()
                .map(|sapi| match sapi {
                    BuildSapi::Cli => "cli",
                    BuildSapi::Embed => "embed",
                })
                .collect::<Vec<_>>()
                .join(", ");
            self.progress(format_args!(
                "Added the PHP build targets Ripht needs: {names}."
            ));
        }

        let archive = source_archive(&home, !self.json).map_err(|error| {
            let message = "Ripht could not download its Rust source.";
            let problem = if error.kind() == io::ErrorKind::InvalidData {
                Problem::reported(
                    CliProblemCode::SourceDownloadFailed,
                    format!("{message} {error}"),
                )
            } else {
                Problem::io(CliProblemCode::SourceDownloadFailed, message, &error)
            };
            self.problem(Some(crate::problem::ProblemPhase::Download), problem)
        })?;
        let release = extract_release_source(archive, scratch.path()).map_err(|error| {
            self.problem(
                Some(crate::problem::ProblemPhase::Download),
                Problem::reported(
                    CliProblemCode::SourceArchiveInvalid,
                    format!("Ripht could not open the downloaded Rust source: {error}."),
                ),
            )
        })?;
        let artifact = scratch.path().join("artifact");
        fs::create_dir(&artifact)
            .map_err(|error| self.build_problem("prepare the build files", &log, &error))?;
        let prefix = artifact.join("php");
        self.progress(format_args!(
            "Checking the C build tools. Build log: {}",
            log.display()
        ));
        let cancel = runtime
            .block_on(async { cancel_on_interrupt() })
            .map_err(|error| self.build_problem("listen for Ctrl-C", &log, &error))?;
        let tree = runtime.block_on(async {
            let result = async {
                let tools = platform_tools(&tool, &cancel).await.map_err(|error| {
                    self.problem(
                        Some(crate::problem::ProblemPhase::Tools),
                        Problem::reported(
                            CliProblemCode::CompilerUnavailable,
                            "Ripht could not use the native C build tools.",
                        )
                        .external(Source::Os, error),
                    )
                })?;
                let overlay = release.join(".github/php-prefix/spc-overlay");
                self.progress(format_args!(
                    "Building PHP {}. This can take several minutes.",
                    craft.recipe.php_version()
                ));
                let staged = static_php_cli::SourceBuild {
                    recipe: &craft.recipe,
                    source: &source,
                    ripht: &interpreter,
                    php_build: OsStr::new("builtin"),
                    store: Some(self.store.root()),
                    workspace: scratch.path(),
                    destination: &prefix,
                    log: &log,
                    iconv_overlay: (!args.no_iconv_overlay).then_some(overlay.as_path()),
                    tools: &tools,
                }
                .run(&cancel)
                .await
                .map_err(|error| {
                    if cancel.is_cancelled() {
                        self.canceled(&log)
                    } else {
                        self.spc_build_problem(&log, error)
                    }
                })?;
                self.stage_metadata(&craft.recipe, &staged, &artifact, scratch.path(), &log)?;
                let worker = self
                    .link_worker(&cargo, &release, &prefix, scratch.path(), &log, &cancel)
                    .await?;
                if cancel.is_cancelled() {
                    return Err(self.canceled(&log));
                }
                BuildTree::from_prefix_artifact(&artifact, &worker, scratch.path())
                    .map_err(|error| self.build_problem("verify the new PHP build", &log, &error))
            }
            .await;
            if cancel.is_cancelled() {
                Err(self.canceled(&log))
            } else {
                result
            }
        })?;
        let outcome = runtime
            .block_on(install(
                self.store_to_change().root(),
                ensure_php_build,
                tree.path(),
                &name,
                scratch,
                &cancel,
                SHUTDOWN_GRACE,
            ))
            .ok_or_else(|| self.canceled(&log))?
            .map_err(|error| self.fail(&error))?;
        if args.select {
            runtime.spawn(end_on_cancel(cancel));
            self.select_installed_build(&name, &outcome.build_id)
        } else {
            self.render_publication(&outcome, &name)
        }
    }

    fn ensure_new_name(&self, name: &BuildName, version: &str) -> Result<(), Box<dyn Error>> {
        if PhpRelease::parse(&format!("{name}.0")).is_some() {
            return Err(self.fail(&StoreError::BuildNameReserved { name: name.clone() }));
        }
        if PhpRelease::parse(name.as_str()).is_some() && name.as_str() != version {
            return Err(self.fail(&StoreError::BuildNameVersionMismatch {
                name: name.clone(),
                version: Some(version.to_owned()),
            }));
        }
        if self
            .store
            .named_builds()
            .map_err(|error| self.fail(&error))?
            .contains_key(name)
        {
            return Err(self.fail(&StoreError::BuildNameTaken { name: name.clone() }));
        }
        Ok(())
    }

    fn scratch(&self, home: &Path) -> Result<TempDir, Box<dyn Error>> {
        let work = home.join("work");
        let io_error = |error| {
            self.problem(
                Some(crate::problem::ProblemPhase::Inputs),
                Problem::io(
                    CliProblemCode::PhpBuildFailed,
                    format!("Ripht could not open '{}'.", home.display()),
                    &error,
                ),
            )
        };
        fs::create_dir_all(home.join("logs")).map_err(io_error)?;
        fs::create_dir_all(&work).map_err(io_error)?;
        let space = rustix::fs::statvfs(&work).map_err(|error| io_error(error.into()))?;
        if u128::from(space.f_bavail) * u128::from(space.f_frsize) < SPACE_BYTES {
            return Err(self.error(
                CliProblemCode::PhpBuildSpace,
                Some(crate::problem::ProblemPhase::Inputs),
                "Free at least 4 GiB where Ripht builds PHP.".to_owned(),
            ));
        }
        tempfile::Builder::new()
            .prefix("build-")
            .tempdir_in(work)
            .map_err(io_error)
    }

    fn stage_metadata(
        &self,
        recipe: &RuntimeRecipe,
        staged: &ripht_build::static_php_cli::StagedPrefix,
        artifact: &Path,
        workspace: &Path,
        log: &Path,
    ) -> Result<(), Box<dyn Error>> {
        let file_error = |error| self.build_problem("prepare the staged PHP build", log, &error);
        let recipe = recipe
            .to_json()
            .map_err(|error| self.build_problem("save the PHP build settings", log, &error))?;
        fs::write(artifact.join("ripht-recipe.json"), recipe).map_err(file_error)?;
        let stage = serde_json::to_vec(&serde_json::json!({
            "identity": staged.prefix.identity(),
            "build_lock": staged.build_lock
        }))
        .map_err(|error| self.build_problem("save the PHP build details", log, &error))?;
        fs::write(artifact.join("stage.json"), stage).map_err(file_error)?;
        fs::rename(
            workspace.join("provider-licenses"),
            artifact.join("provider-licenses"),
        )
        .map_err(file_error)?;
        Ok(())
    }

    async fn link_worker(
        &self,
        cargo: &Path,
        release: &Path,
        prefix: &Path,
        workspace: &Path,
        log: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, Box<dyn Error>> {
        self.progress(format_args!("Linking Ripht against the new PHP build."));
        let failed = |detail: Option<&dyn Error>| {
            let mut problem = Problem::reported(
                CliProblemCode::WorkerBuildFailed,
                format!(
                    "Cargo could not link Ripht with the new PHP build. See '{}'.",
                    log.display()
                ),
            );
            if let Some(error) = detail {
                problem = problem.external(Source::Cargo, error);
            }
            self.problem(Some(crate::problem::ProblemPhase::Worker), problem)
        };
        let target = workspace.join("target");
        let php = php_version(prefix)
            .and_then(|version| PhpRelease::parse(&version))
            .ok_or_else(|| failed(None))?;
        let file = OpenOptions::new()
            .append(true)
            .open(log)
            .map_err(|error| failed(Some(&error)))?;
        let stderr = file.try_clone().map_err(|error| failed(Some(&error)))?;
        let command = Command::new(cargo)
            .args(["build", "--manifest-path"])
            .arg(release.join("Cargo.toml"))
            .args(["--locked", "--release", "-p", "ripht-cli", "--bin", "ripht"])
            .current_dir(release)
            .env("CARGO_TARGET_DIR", &target)
            .env(PHP_PREFIX_ENV, prefix)
            .env(PHP_VERSION_ENV, php.branch())
            .env_remove("CARGO_BUILD_TARGET")
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped)
            .stdout_raw_tee(tokio::fs::File::from_std(file))
            .stderr_raw_tee(tokio::fs::File::from_std(stderr))
            .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(1024 * 1024))
            .cancel_on(cancel.clone())
            .cancel_grace(SHUTDOWN_GRACE);
        let result = async { command.start().await?.drain().await }.await;
        if cancel.is_cancelled() {
            return Err(self.canceled(log));
        }
        if result.map_err(|error| failed(Some(&error)))? != Outcome::Exited(0) {
            return Err(failed(None));
        }
        let worker = workspace.join("ripht");
        fs::copy(target.join("release/ripht"), &worker).map_err(|error| failed(Some(&error)))?;
        Ok(worker)
    }

    fn progress(&self, text: std::fmt::Arguments<'_>) {
        if !self.json {
            let _ = writeln!(io::stderr().lock(), "{text}");
        }
    }

    fn build_problem(&self, operation: &str, log: &Path, error: &dyn Error) -> Box<dyn Error> {
        self.problem(
            Some(crate::problem::ProblemPhase::Build),
            Problem::reported(
                CliProblemCode::PhpBuildFailed,
                format!("Ripht could not {operation}. See '{}'.", log.display()),
            )
            .debug(ripht_build::build_diagnostic(error)),
        )
    }

    fn spc_build_problem(
        &self,
        log: &Path,
        error: static_php_cli::SourceBuildError,
    ) -> Box<dyn Error> {
        let message = format!("Ripht could not build PHP. See '{}'.", log.display());
        let problem = match error {
            static_php_cli::SourceBuildError::Probe { operation, detail } => Problem::reported(
                CliProblemCode::PhpBuildFailed,
                format!("Ripht could not {operation}. See '{}'.", log.display()),
            )
            .external(Source::Spc, detail),
            static_php_cli::SourceBuildError::Php(_)
            | static_php_cli::SourceBuildError::ThreadSafePhp
            | static_php_cli::SourceBuildError::Overlay(_) => Problem::reported(
                CliProblemCode::PhpBuildFailed,
                format!("{error} Build log: '{}'.", log.display()),
            ),
            _ => Problem::reported(CliProblemCode::PhpBuildFailed, message)
                .debug(ripht_build::build_diagnostic(&error)),
        };
        self.problem(Some(crate::problem::ProblemPhase::Build), problem)
    }

    fn canceled(&self, log: &Path) -> Box<dyn Error> {
        self.error(
            CliProblemCode::PhpBuildCanceled,
            Some(ProblemPhase::Build),
            format!("PHP build canceled. See '{}'.", log.display()),
        )
    }
}

/// A token that Ctrl-C cancels, for as long as the runtime that called this lives.
fn cancel_on_interrupt() -> io::Result<CancellationToken> {
    let cancel = CancellationToken::new();
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            if interrupt.recv().await.is_some() {
                cancel.cancel();
            }
        }
    });

    Ok(cancel)
}

/// Ends the process as Ctrl-C does by default.
async fn end_on_cancel(cancel: CancellationToken) {
    cancel.cancelled().await;
    exit_by_signal(ObservedSignal::Interrupt)
}

/// Installs the build at `source`, a directory in `scratch`, as `name`. `None` when
/// `cancel` ended it first. A canceled install has `grace` to finish.
///
/// An install that waits for another command has written nothing, so it is left
/// waiting on its thread until this process ends.
async fn install(
    store: &Path,
    validate: Validator,
    source: &Path,
    name: &BuildName,
    scratch: TempDir,
    cancel: &CancellationToken,
    grace: Duration,
) -> Option<Result<BuildPublicationOutcome, StoreError>> {
    let (finished, mut installed) = tokio::sync::oneshot::channel();
    std::thread::spawn({
        let (store, source, name) = (store.to_path_buf(), source.to_path_buf(), name.clone());
        move || {
            let outcome = BuildStore::open(store, validate)
                .and_then(|store| store.install_named(&source, &name));
            let _ = finished.send(outcome);
        }
    });
    tokio::select! {
        outcome = &mut installed => {
            return Some(outcome.expect("the install thread sends its outcome"));
        }
        () = cancel.cancelled() => {}
    }

    // An install that is copying fails without its source and removes its copy.
    drop(scratch);
    match tokio::time::timeout(grace, installed).await {
        Ok(Ok(Ok(outcome))) => Some(Ok(outcome)),
        _ => None,
    }
}

fn source_problem(
    error: &static_php_cli::SourceError,
    build_arguments: &[String],
    found: Option<&str>,
) -> Problem {
    if let static_php_cli::SourceError::Git { checkout, source } = error {
        let problem = Problem::reported(
            CliProblemCode::SpcSourceInvalid,
            format!(
                "Git couldn't read the static-php-cli checkout at '{}'.",
                checkout.display()
            ),
        );
        return match source.stderr().map(str::trim) {
            Some(text) if !text.is_empty() => problem.external(Source::Git, text),
            _ => problem.external(Source::Git, source),
        };
    }
    let message = match found {
        Some(version) => format!("{error} It reports static-php-cli {}.", printable(version)),
        None => error.to_string(),
    };
    let mut problem = Problem::reported(CliProblemCode::SpcSourceInvalid, message);
    if let Some(next) = error.next_command(STATIC_PHP_CLI_REPOSITORY, build_arguments) {
        problem = problem.next(next);
    }
    problem
}

/// The arguments that repeat this build with another `--spc`.
fn build_arguments(args: &BuildArgs, config: Option<&Path>) -> Vec<String> {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut arguments = Vec::new();

    if let Some(config) = config {
        arguments.extend(["--config".to_owned(), text(config)]);
    }
    if let Some(name) = &args.name {
        arguments.extend(["--name".to_owned(), name.clone()]);
    }
    if let Some(store) = &args.options.build_store {
        arguments.extend(["--build-store".to_owned(), text(store)]);
    }
    if args.select {
        arguments.push("--use".to_owned());
    }
    if args.no_iconv_overlay {
        arguments.push("--no-iconv-overlay".to_owned());
    }
    arguments.extend(["--".to_owned(), text(&args.craft)]);

    arguments
}

fn read_craft(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?
        .take(CRAFT_LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > CRAFT_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "craft.yml is too large",
        ));
    }
    Ok(text)
}

fn find_program(name: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths)
        .map(|directory| directory.join(name))
        .find(|file| crate::locations::is_executable(file))
        .and_then(|path| std::path::absolute(path).ok())
}

/// Refuses a Cargo older than the project's MSRV, and one whose version check fails.
async fn ensure_cargo_version(cargo: &Path) -> Result<(), Box<Problem>> {
    let command = Command::new(cargo)
        .arg("--version")
        .timeout(Duration::from_secs(10))
        .timeout_grace(Duration::from_millis(200))
        .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(4096));
    let unavailable = || {
        Problem::reported(
            CliProblemCode::CargoVersionUnavailable,
            format!(
                "Ripht could not check the version of Cargo at '{}'. Run that executable with --version.",
                cargo.display()
            ),
        )
    };
    let output = JobRunner::new()
        .output_bytes(&command)
        .await
        .map_err(|error| Box::new(unavailable().external(Source::Os, error)))?;
    if output.outcome() != Outcome::Exited(0) {
        let mut problem = unavailable().debug(format!("{:?}", output.outcome()));
        if !output.stderr().is_empty() {
            problem = problem.external(Source::Cargo, output.stderr());
        }
        return Err(Box::new(problem));
    }

    let stdout = String::from_utf8_lossy(output.stdout());
    let minimum =
        rust_release(env!("CARGO_PKG_RUST_VERSION")).expect("Cargo supplies the project MSRV");
    if stdout
        .split_whitespace()
        .nth(1)
        .and_then(rust_release)
        .is_some_and(|release| release >= minimum)
    {
        return Ok(());
    }

    let found = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no version");
    Err(Box::new(Problem::reported(
        CliProblemCode::CargoVersionUnsupported,
        format!(
            "Ripht needs Cargo {} or later. The Cargo at '{}' reported '{}'.",
            env!("CARGO_PKG_RUST_VERSION"),
            cargo.display(),
            printable(found)
        ),
    )))
}

fn rust_release(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

async fn platform_tools(
    tool: &Path,
    cancel: &CancellationToken,
) -> Result<static_php_cli::PlatformTools, Box<dyn Error>> {
    #[cfg(target_os = "linux")]
    {
        let _ = cancel;
        Ok(static_php_cli::PlatformTools::linux(tool.canonicalize()?)?)
    }
    #[cfg(target_os = "macos")]
    {
        let command = Command::new(tool)
            .timeout(Duration::from_secs(10))
            .cancel_on(cancel.clone())
            .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(4096));
        let clang = command.clone().args(["-f", "clang"]).run().await?;
        let sdk = command.arg("--show-sdk-path").run().await?;
        Ok(static_php_cli::PlatformTools::macos(
            clang.trim(),
            sdk.trim(),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
    use std::sync::LazyLock;
    use std::thread;
    use std::time::Instant;

    use ripht_build::BuildPublicationDisposition;
    use ripht_runtime_manifest::{PHP_VERSION_HEADER, REQUIRED_PHP_HEADERS};

    use super::*;
    use crate::waiting::STORE_LOCK;

    const STORE: &str = "RIPHT_TEST_STORE";
    const SCRATCH: &str = "RIPHT_TEST_SCRATCH";
    const ACCEPT: Validator = |_| Ok(());

    /// A store that holds the build `custom-cedar`.
    fn store_with_a_build(root: &Path) -> BuildStore<Validator> {
        let store = BuildStore::open(root.join("builds"), ACCEPT).unwrap();
        store
            .install_named(&source(root, "cedar"), &name("custom-cedar"))
            .unwrap();
        store
    }

    fn source(root: &Path, name: &str) -> PathBuf {
        let source = root.join(name);
        fs::create_dir(&source).unwrap();
        fs::write(source.join("worker"), name).unwrap();
        source
    }

    fn name(name: &str) -> BuildName {
        BuildName::parse(name).unwrap()
    }

    /// The store's lock, held as another command holds it.
    fn lock(store: &BuildStore<Validator>) -> File {
        let lock = File::open(store.root().join(STORE_LOCK)).unwrap();
        lock.lock().unwrap();
        lock
    }

    fn entries(directory: &Path) -> usize {
        fs::read_dir(directory).unwrap().count()
    }

    fn assert_holds_only_the_first_build(store: &BuildStore<Validator>) {
        for (directory, expected) in [("by-id", 1), ("staging", 0), ("transactions", 0)] {
            assert_eq!(
                entries(&store.root().join(directory)),
                expected,
                "{directory}"
            );
        }
        assert!(
            store
                .named_builds()
                .unwrap()
                .keys()
                .eq([&name("custom-cedar")])
        );
    }

    /// Another process that runs one of this module's ignored tests.
    struct Process {
        child: Child,
        /// Open until the process ends, because its test harness writes a result.
        _output: BufReader<ChildStdout>,
    }

    impl Process {
        /// Starts `test` and waits until it listens for Ctrl-C.
        fn start(test: &str, store: &BuildStore<Validator>, scratch: &Path) -> Self {
            let mut child = Command::new(env::current_exe().unwrap())
                .args(["--ignored", "--exact", "--nocapture", "--test-threads=1"])
                .arg(format!("build_commands::build::tests::{test}"))
                .env(STORE, store.root())
                .env(SCRATCH, scratch)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            let listens = output
                .by_ref()
                .lines()
                .any(|line| line.unwrap().ends_with("listening"));
            let process = Self {
                child,
                _output: output,
            };
            assert!(listens, "{test} ended before it listened");
            thread::sleep(Duration::from_millis(200));
            process
        }

        fn press_ctrl_c(&mut self) -> ExitStatus {
            // SAFETY: the PID names the live child this value owns.
            let sent = unsafe { libc::kill(self.child.id().try_into().unwrap(), libc::SIGINT) };
            assert_eq!(sent, 0);
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return status;
                }
                assert!(Instant::now() < deadline, "Ctrl-C did not end the process");
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn ctrl_c_ends_an_install_that_waits_for_another_command() {
        let root = TempDir::new().unwrap();
        let store = store_with_a_build(root.path());
        let scratch = root.path().join("work");
        fs::create_dir(&scratch).unwrap();
        let _other = lock(&store);
        let mut installing = Process::start("installing_process", &store, &scratch);

        let status = installing.press_ctrl_c();

        assert!(status.success(), "{status}");
        assert_eq!(entries(&scratch), 0);
        assert_holds_only_the_first_build(&store);
    }

    #[test]
    #[ignore = "started by ctrl_c_ends_an_install_that_waits_for_another_command"]
    fn installing_process() {
        let (Some(store), Some(scratch)) = (env::var_os(STORE), env::var_os(SCRATCH)) else {
            return;
        };
        let runtime = runtime();
        let cancel = runtime.block_on(async { cancel_on_interrupt() }).unwrap();
        let scratch = TempDir::new_in(scratch).unwrap();
        let source = source(scratch.path(), "pine");
        writeln!(io::stdout(), "listening").unwrap();

        let outcome = runtime.block_on(install(
            store.as_ref(),
            ACCEPT,
            &source,
            &name("custom-pine"),
            scratch,
            &cancel,
            SHUTDOWN_GRACE,
        ));

        assert!(outcome.is_none(), "{outcome:?}");
    }

    #[test]
    fn ctrl_c_ends_a_selection_that_waits_for_another_command() {
        let root = TempDir::new().unwrap();
        let store = store_with_a_build(root.path());
        let _other = lock(&store);
        let mut selecting = Process::start("selecting_process", &store, root.path());

        let status = selecting.press_ctrl_c();

        assert_eq!(status.signal(), Some(libc::SIGINT), "{status}");
    }

    #[test]
    #[ignore = "started by ctrl_c_ends_a_selection_that_waits_for_another_command"]
    fn selecting_process() {
        let Some(store) = env::var_os(STORE) else {
            return;
        };
        let store = BuildStore::open(store, ACCEPT).unwrap();
        let name = name("custom-cedar");
        let lease = store.lease_named(&name).unwrap();
        let runtime = runtime();
        let cancel = runtime.block_on(async { cancel_on_interrupt() }).unwrap();
        runtime.spawn(end_on_cancel(cancel));
        writeln!(io::stdout(), "listening").unwrap();

        let selection = store.select_named(&name, lease.build_id());

        panic!("Ctrl-C did not end the selection: {selection:?}");
    }

    #[tokio::test]
    async fn cargo_is_told_the_version_of_the_new_php_build() {
        let root = TempDir::new().unwrap();
        let cargo = root.path().join("cargo");
        fs::write(
            &cargo,
            "#!/bin/sh\nmkdir -p \"$CARGO_TARGET_DIR/release\" && printf '%s' \"$RIPHT_PHP_VERSION\" > \"$CARGO_TARGET_DIR/release/ripht\"\n",
        )
        .unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let prefix = root.path().join("prefix");
        for header in REQUIRED_PHP_HEADERS.into_iter().chain([PHP_VERSION_HEADER]) {
            let header = prefix.join("include/php").join(header);
            fs::create_dir_all(header.parent().unwrap()).unwrap();
            fs::write(header, "#define PHP_VERSION \"8.4.29\"\n").unwrap();
        }
        let log = root.path().join("build.log");
        fs::write(&log, "").unwrap();
        let session = Session {
            label: CommandName::Build,
            json: true,
            config: None,
            store: store_with_a_build(root.path()),
        };

        let worker = session
            .link_worker(
                &cargo,
                root.path(),
                &prefix,
                root.path(),
                &log,
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(fs::read_to_string(worker).unwrap(), "8.4");
    }

    #[tokio::test]
    async fn a_canceled_install_whose_turn_comes_leaves_no_files() {
        let root = TempDir::new().unwrap();
        let store = store_with_a_build(root.path());
        let scratch = TempDir::new_in(root.path()).unwrap();
        let work = scratch.path().to_path_buf();
        let source = source(&work, "pine");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let other = lock(&store);
        let other = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while work.exists() {
                assert!(
                    Instant::now() < deadline,
                    "the canceled install kept its files"
                );
                thread::sleep(Duration::from_millis(1));
            }
            drop(other);
        });

        let outcome = install(
            store.root(),
            ACCEPT,
            &source,
            &name("custom-pine"),
            scratch,
            &cancel,
            Duration::from_secs(60),
        )
        .await;

        other.join().unwrap();
        assert!(outcome.is_none(), "{outcome:?}");
        assert_holds_only_the_first_build(&store);
    }

    #[tokio::test]
    async fn an_install_that_finishes_after_ctrl_c_is_reported() {
        static CANCEL: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);
        let root = TempDir::new().unwrap();
        let store = store_with_a_build(root.path());
        let scratch = TempDir::new_in(root.path()).unwrap();
        let source = source(scratch.path(), "pine");
        let name = name("custom-pine");

        let outcome = install(
            store.root(),
            |_| {
                CANCEL.cancel();
                Ok(())
            },
            &source,
            &name,
            scratch,
            &CANCEL,
            Duration::from_secs(60),
        )
        .await;

        let outcome = outcome.expect("an outcome").unwrap();
        assert_eq!(outcome.disposition, BuildPublicationDisposition::Published);
        assert_eq!(
            store.named_builds().unwrap().get(&name),
            Some(&outcome.build_id)
        );
    }
}
