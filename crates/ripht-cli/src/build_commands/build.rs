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
use ripht::build::{BuildName, BuildSapi};
use ripht::config::PhpSelection;
use ripht_build::{BuildTree, RuntimeRecipe, static_php_cli};

use super::{Session, StoreError, add::extract_release_source, download::source_archive};
use crate::build_args::BuildArgs;
use crate::locations::{home_problem, ripht_home};
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase, Source};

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
                format!("Ripht couldn't read '{}'.", args.craft.display()),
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
                "Ripht couldn't find its running executable.",
                &error,
            ))
        })?;
        let interpreter = match &selected {
            PhpSelection::ExplicitBuiltin | PhpSelection::FallbackBuiltin => launcher,
            PhpSelection::Environment(lease)
            | PhpSelection::Project { build: lease, .. }
            | PhpSelection::GlobalDefault(lease) => lease.worker(),
        };

        let home = ripht_home()
            .and_then(|home| {
                home.ok_or_else(|| io::Error::other("Set RIPHT_HOME to a writable directory."))
            })
            .map_err(|error| inputs(home_problem(&error)))?;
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| {
                inputs(Problem::io(
                    CliProblemCode::PhpBuildFailed,
                    "Ripht couldn't start the PHP build.",
                    &error,
                ))
            })?;
        runtime
            .block_on(ensure_cargo_version(&cargo))
            .map_err(|problem| inputs(*problem))?;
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
            let message = "Ripht couldn't download its Rust source.";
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
                    "Ripht couldn't open the downloaded Rust source.",
                )
                .debug(error),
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
        let tree = runtime.block_on(async {
            let cancel = CancellationToken::new();
            let mut interrupt =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                    .map_err(|error| self.build_problem("listen for Ctrl-C", &log, &error))?;
            let watcher = tokio::spawn({
                let cancel = cancel.clone();
                async move {
                    if interrupt.recv().await.is_some() {
                        cancel.cancel();
                    }
                }
            });
            let result = async {
                let tools = platform_tools(&tool, &cancel).await.map_err(|error| {
                    self.problem(
                        Some(crate::problem::ProblemPhase::Tools),
                        Problem::reported(
                            CliProblemCode::CompilerUnavailable,
                            "Ripht couldn't use the native C build tools.",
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
            watcher.abort();
            if cancel.is_cancelled() {
                Err(self.canceled(&log))
            } else {
                result
            }
        })?;
        let outcome = self
            .store
            .install_named(tree.path(), &name)
            .map_err(|error| self.fail(&error))?;
        if args.select {
            self.select_installed_build(&name, &outcome.build_id)
        } else {
            self.render_publication(&outcome, &name)
        }
    }

    fn ensure_new_name(&self, name: &BuildName, version: &str) -> Result<(), Box<dyn Error>> {
        use ripht_runtime_manifest::PhpRelease;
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

    fn scratch(&self, home: &Path) -> Result<tempfile::TempDir, Box<dyn Error>> {
        let work = home.join("work");
        let io_error = |error| {
            self.problem(
                Some(crate::problem::ProblemPhase::Inputs),
                Problem::io(
                    CliProblemCode::PhpBuildFailed,
                    format!("Ripht couldn't open '{}'.", home.display()),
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
                    "Cargo couldn't link Ripht with the new PHP build. See '{}'.",
                    log.display()
                ),
            );
            if let Some(error) = detail {
                problem = problem.external(Source::Cargo, error);
            }
            self.problem(Some(crate::problem::ProblemPhase::Worker), problem)
        };
        let target = workspace.join("target");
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
            .env("RIPHT_PHP_SAPI_PREFIX", prefix)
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
                format!("Ripht couldn't {operation}. See '{}'.", log.display()),
            )
            .debug(error),
        )
    }

    fn spc_build_problem(
        &self,
        log: &Path,
        error: static_php_cli::SourceBuildError,
    ) -> Box<dyn Error> {
        let message = format!("Ripht couldn't build PHP. See '{}'.", log.display());
        let problem = match error {
            static_php_cli::SourceBuildError::Probe { operation, detail } => Problem::reported(
                CliProblemCode::PhpBuildFailed,
                format!("Ripht couldn't {operation}. See '{}'.", log.display()),
            )
            .external(Source::Spc, detail),
            static_php_cli::SourceBuildError::Php(_)
            | static_php_cli::SourceBuildError::ThreadSafePhp
            | static_php_cli::SourceBuildError::Overlay(_) => Problem::reported(
                CliProblemCode::PhpBuildFailed,
                format!("{error} Build log: '{}'.", log.display()),
            ),
            _ => Problem::reported(CliProblemCode::PhpBuildFailed, message).debug(error),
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

fn source_problem(
    error: &static_php_cli::SourceError,
    build_arguments: &[String],
    found: Option<&str>,
) -> Problem {
    let message = match found {
        Some(version) => format!(
            "{error} It reports static-php-cli {}.",
            version.escape_default()
        ),
        None => error.to_string(),
    };
    let mut problem = Problem::reported(CliProblemCode::SpcSourceInvalid, message);
    if let static_php_cli::SourceError::Git { source, .. } = error {
        problem = match source.stderr().map(str::trim) {
            Some(text) if !text.is_empty() => problem.external(Source::Git, text),
            _ => problem.external(Source::Git, source),
        };
    }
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
                "Ripht couldn't check the version of Cargo at '{}'. Run that executable with --version.",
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
            found.escape_default()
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
