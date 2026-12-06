//! Builds a static PHP prefix that `ripht-php-sapi` links, without linking PHP.
//!
//! `craft` renders the Static PHP CLI manifest for a recipe; Static PHP CLI then
//! runs from its source tree on a patched PHP; `stage` turns that run's
//! workspace into a validated prefix carrying a schema-5 link plan.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use ripht_build::{
    RuntimeRecipe, StaticPhpCliPlatformExecution, StaticPhpCliPlatformTools,
    collect_static_php_cli_platform_inputs, materialize_static_php_cli_prefix,
    read_static_php_cli_output, render_static_php_cli_craft, source_build_lock,
    static_php_cli_execution_target,
};
use ripht_runtime_manifest::ProviderPin;
use serde_json::json;

const PLATFORM_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const PLATFORM_TOOL_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const PLATFORM_TOOL_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Parser)]
#[command(version, about = "Build a static PHP prefix for ripht-php-sapi")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the Static PHP CLI craft manifest for a recipe.
    Craft(CraftArgs),
    /// Turn a finished Static PHP CLI workspace into a validated prefix.
    Stage(StageArgs),
}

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

#[derive(Debug, Args)]
struct StageArgs {
    /// Runtime recipe JSON file the workspace was built from.
    #[arg(long, value_name = "FILE")]
    recipe: PathBuf,
    /// Static PHP CLI workspace: buildroot/, downloads/, source/php-src/.
    #[arg(long, value_name = "DIR")]
    workspace: PathBuf,
    /// Static PHP CLI version the run recorded in buildroot/build-manifest.json.
    #[arg(long, value_name = "VERSION")]
    provider_version: String,
    /// Git commit of the Static PHP CLI source tree the run used.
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
        Command::Craft(args) => craft(args),
        Command::Stage(args) => stage(args),
    }
}

fn read_recipe(path: &PathBuf) -> Result<RuntimeRecipe, Box<dyn Error>> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read recipe {}: {error}", path.display()))?;
    RuntimeRecipe::from_json(&text)
        .map_err(|error| format!("invalid recipe {}: {error}", path.display()).into())
}

fn craft(args: CraftArgs) -> Result<(), Box<dyn Error>> {
    let recipe = read_recipe(&args.recipe)?;
    let archives = args.sources.into_iter().collect::<BTreeMap<_, _>>();
    print!(
        "{}",
        render_static_php_cli_craft(&recipe, &archives, &args.staging)?
    );
    Ok(())
}

fn stage(args: StageArgs) -> Result<(), Box<dyn Error>> {
    let recipe = read_recipe(&args.recipe)?;
    let tools = match (recipe.target().os(), &args.sdk) {
        (Some("macos"), Some(sdk)) => StaticPhpCliPlatformTools::macos(&args.compiler, sdk)?,
        (Some("macos"), None) => return Err("a macOS prefix needs --sdk".into()),
        (Some("linux"), None) => StaticPhpCliPlatformTools::linux(&args.compiler)?,
        (Some("linux"), Some(_)) => return Err("--sdk applies to macOS prefixes only".into()),
        _ => {
            return Err(format!(
                "no static PHP prefix for target {}",
                recipe.target().triple()
            )
            .into());
        }
    };
    let output = read_static_php_cli_output(&recipe, &args.workspace)?;
    // The build metadata marks a run from source and names its commit; the
    // version before `+` is the one the run recorded.
    let provider = ProviderPin::new(
        "static-php-cli",
        format!(
            "{}+source.{}",
            args.provider_version, args.provider_source_commit
        ),
        static_php_cli_execution_target()?,
        &args.provider_source_sha256,
    )?;
    let build_lock = source_build_lock(&recipe, output, provider)?;

    let execution = StaticPhpCliPlatformExecution::new(
        PLATFORM_TOOL_TIMEOUT,
        PLATFORM_TOOL_SHUTDOWN_GRACE,
        PLATFORM_TOOL_OUTPUT_LIMIT_BYTES,
    )?;
    let platform = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(collect_static_php_cli_platform_inputs(
            recipe.target(),
            &tools,
            &execution,
        ))?;

    let prefix = materialize_static_php_cli_prefix(
        &recipe,
        &build_lock,
        &args.workspace,
        &args.out,
        &platform,
    )?;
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
