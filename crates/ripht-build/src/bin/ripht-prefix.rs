//! CLI helper binary (`ripht-prefix`) for building and staging static PHP
//! prefixes that `ripht-php-sapi` links against.
//!
//! - `craft` (Unix): renders a `static-php-cli` `craft.yml` from a
//!   [`RuntimeRecipe`] JSON file.
//! - `stage` (Unix): turns a finished `static-php-cli` workspace into a
//!   validated static PHP prefix with `lib/ripht-link-plan.json`.
//! - `stage-windows` (Windows): writes `ripht\ripht-recipe.json`,
//!   `ripht\build-lock.json`, and `lib\ripht-link-plan.json` into a staged
//!   Windows PHP prefix.

#[cfg(unix)]
use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(unix)]
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use ripht_build::RuntimeRecipe;
#[cfg(windows)]
use ripht_build::static_php_cli::record_windows_provenance;
#[cfg(unix)]
use ripht_build::{
    static_php_cli::PlatformExecution, static_php_cli::PlatformTools, static_php_cli::StagedPrefix,
    static_php_cli::execution_target, static_php_cli::render_craft, static_php_cli::stage_prefix,
};
use ripht_runtime_manifest::ProviderPin;
use serde_json::json;

#[cfg(unix)]
const PLATFORM_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(unix)]
const PLATFORM_TOOL_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
#[cfg(unix)]
const PLATFORM_TOOL_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Parser)]
#[command(version, about = "Build a static PHP prefix for ripht-php-sapi")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the static-php-cli craft manifest for a recipe.
    #[cfg(unix)]
    Craft(CraftArgs),
    /// Turn a finished static-php-cli workspace into a validated prefix.
    #[cfg(unix)]
    Stage(StageArgs),
    /// Record the recipe, build lock, and link plan in a Windows prefix staged
    /// from a finished static-php-cli workspace.
    #[cfg(windows)]
    StageWindows(StageWindowsArgs),
}

#[cfg(unix)]
#[derive(Debug, Args)]
struct CraftArgs {
    /// Runtime recipe JSON file.
    #[arg(long, value_name = "FILE")]
    recipe: PathBuf,
    /// Existing directory that receives the verified source-override archives.
    #[arg(long, value_name = "DIR")]
    staging: PathBuf,
    /// A recipe source override's archive, as NAME=PATH.
    #[arg(long = "source", value_name = "NAME=PATH", value_parser = parse_source)]
    sources: Vec<(String, PathBuf)>,
}

#[cfg(unix)]
#[derive(Debug, Args)]
struct StageArgs {
    /// Runtime recipe JSON file the workspace was built from.
    #[arg(long, value_name = "FILE")]
    recipe: PathBuf,
    /// static-php-cli workspace: buildroot/, downloads/, source/php-src/.
    #[arg(long, value_name = "DIR")]
    workspace: PathBuf,
    /// static-php-cli version the run recorded in buildroot/build-manifest.json.
    #[arg(long, value_name = "VERSION")]
    provider_version: String,
    /// Git commit of the static-php-cli source tree the run used.
    #[arg(long, value_name = "COMMIT", value_parser = parse_commit)]
    provider_source_commit: String,
    /// SHA-256 of that source tree (`git archive --format=tar <COMMIT>`).
    #[arg(long, value_name = "SHA256")]
    provider_source_sha256: String,
    /// C compiler the run used.
    #[arg(long, value_name = "PATH")]
    compiler: PathBuf,
    /// macOS SDK directory the run used; macOS prefixes only.
    #[arg(long, value_name = "DIR")]
    sdk: Option<PathBuf>,
    /// Destination prefix; it must not exist.
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
}

#[cfg(windows)]
#[derive(Debug, Args)]
struct StageWindowsArgs {
    /// Runtime recipe JSON file the workspace was built from.
    #[arg(long, value_name = "FILE")]
    recipe: PathBuf,
    /// static-php-cli workspace: buildroot\, downloads\, source\php-src\.
    #[arg(long, value_name = "DIR")]
    workspace: PathBuf,
    /// static-php-cli version the run recorded in buildroot\build-manifest.json.
    #[arg(long, value_name = "VERSION")]
    provider_version: String,
    /// Git commit of the static-php-cli source tree the run used.
    #[arg(long, value_name = "COMMIT", value_parser = parse_commit)]
    provider_source_commit: String,
    /// SHA-256 of that source tree (`git archive --format=tar <COMMIT>`).
    #[arg(long, value_name = "SHA256")]
    provider_source_sha256: String,
    /// File holding the run's `spc spc-config <extensions> --libs` output.
    #[arg(long, value_name = "FILE")]
    spc_libs: PathBuf,
    /// The staged prefix: include\ and lib\, with no recipe, build lock, or
    /// link plan yet.
    #[arg(long, value_name = "DIR")]
    prefix: PathBuf,
}

#[cfg(unix)]
fn parse_source(value: &str) -> Result<(String, PathBuf), String> {
    let (name, path) = value
        .split_once('=')
        .ok_or_else(|| format!("expected NAME=PATH, found {value:?}"))?;
    if name.is_empty() || path.is_empty() {
        return Err(format!("expected NAME=PATH, found {value:?}"));
    }
    Ok((name.to_string(), PathBuf::from(path)))
}

fn parse_commit(value: &str) -> Result<String, String> {
    if value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        Ok(value.to_string())
    } else {
        Err(format!(
            "expected a 40-character lowercase commit, found {value:?}"
        ))
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ripht-prefix: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    match cli.command {
        #[cfg(unix)]
        Command::Craft(args) => craft(args),
        #[cfg(unix)]
        Command::Stage(args) => stage(args),
        #[cfg(windows)]
        Command::StageWindows(args) => stage_windows(args),
    }
}

fn read_recipe(path: &PathBuf) -> Result<RuntimeRecipe, Box<dyn Error>> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read recipe {}: {error}", path.display()))?;
    RuntimeRecipe::from_json(&text)
        .map_err(|error| format!("invalid recipe {}: {error}", path.display()).into())
}

#[cfg(unix)]
fn craft(args: CraftArgs) -> Result<(), Box<dyn Error>> {
    let recipe = read_recipe(&args.recipe)?;
    let archives = args.sources.into_iter().collect::<BTreeMap<_, _>>();
    print!(
        "{}",
        static_php_cli::render_craft(&recipe, &archives, &args.staging)?
    );
    Ok(())
}

#[cfg(unix)]
fn stage(args: StageArgs) -> Result<(), Box<dyn Error>> {
    let recipe = read_recipe(&args.recipe)?;
    let tools = match (recipe.target().os(), &args.sdk) {
        (Some("macos"), Some(sdk)) => static_php_cli::PlatformTools::macos(&args.compiler, sdk)?,
        (Some("macos"), None) => return Err("a macOS prefix needs --sdk".into()),
        (Some("linux"), None) => static_php_cli::PlatformTools::linux(&args.compiler)?,
        (Some("linux"), Some(_)) => return Err("--sdk applies to macOS prefixes only".into()),
        _ => {
            return Err(format!(
                "no static PHP prefix for target {}",
                recipe.target().as_str()
            )
            .into());
        }
    };
    // The build metadata marks a run from source and names its commit; the
    // version before `+` is the one the run recorded.
    let provider = ProviderPin::new(
        "static-php-cli",
        format!(
            "{}+source.{}",
            args.provider_version, args.provider_source_commit
        ),
        static_php_cli::execution_target()?,
        &args.provider_source_sha256,
    )?;
    let execution = static_php_cli::PlatformExecution::new(
        PLATFORM_TOOL_TIMEOUT,
        PLATFORM_TOOL_SHUTDOWN_GRACE,
        PLATFORM_TOOL_OUTPUT_LIMIT_BYTES,
    )?;
    let static_php_cli::StagedPrefix { prefix, build_lock } =
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(static_php_cli::stage_prefix(
                &recipe,
                &args.workspace,
                &args.out,
                provider,
                &tools,
                &execution,
            ))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "prefix": prefix.path(),
            "php_version": recipe.php_version(),
            "recipe": recipe,
            "identity": prefix.identity(),
            "build_lock": build_lock,
        }))?
    );
    Ok(())
}

#[cfg(windows)]
fn stage_windows(args: StageWindowsArgs) -> Result<(), Box<dyn Error>> {
    let recipe = read_recipe(&args.recipe)?;
    let spc_libs = fs::read_to_string(&args.spc_libs)
        .map_err(|error| format!("cannot read {}: {error}", args.spc_libs.display()))?;
    // The run executed on the recipe's own target, from the named source tree.
    let provider = ProviderPin::new(
        "static-php-cli",
        format!(
            "{}+source.{}",
            args.provider_version, args.provider_source_commit
        ),
        recipe.target().clone(),
        &args.provider_source_sha256,
    )?;
    let build_lock = static_php_cli::record_windows_provenance(
        &recipe,
        &args.workspace,
        &args.prefix,
        provider,
        &spc_libs,
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "prefix": args.prefix,
            "php_version": recipe.php_version(),
            "recipe": recipe,
            "build_lock": build_lock,
        }))?
    );
    Ok(())
}
