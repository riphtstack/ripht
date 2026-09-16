//! Reviewed Static PHP CLI provider reconstruction.

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use ripht_build::{
    ProviderExecutablePublication, StaticPhpCliBootstrapExecution, StaticPhpCliBootstrapInputs,
    StaticPhpCliBootstrapTools, bootstrap_reviewed_static_php_cli_provider,
    reviewed_static_php_cli_provider,
};
use ripht_runtime_manifest::RuntimeTargetTriple;

use crate::DynResult;

/// Inputs for reconstructing one reviewed provider executable.
#[derive(Debug, Args)]
pub(crate) struct RebuildStaticPhpCliProvider {
    /// Local Static PHP CLI Git repository containing the reviewed commit.
    #[arg(long)]
    source_repository: PathBuf,

    /// Provider execution target, expressed as a Rust target triple.
    #[arg(long)]
    target: String,

    /// Previously downloaded PHP micro archive named by the reviewed catalog.
    #[arg(long)]
    micro_archive: PathBuf,

    /// Destination for the verified provider executable.
    #[arg(long)]
    output: PathBuf,

    /// Absolute Git executable path.
    #[arg(long)]
    git: PathBuf,

    /// Absolute patch executable path.
    #[arg(long)]
    patch: PathBuf,

    /// Absolute Composer executable path.
    #[arg(long)]
    composer: PathBuf,

    /// Absolute PHP executable path.
    #[arg(long)]
    php: PathBuf,

    /// Per-command timeout in seconds.
    #[arg(long, default_value_t = 1_800)]
    command_timeout_seconds: u64,

    /// Complete reconstruction timeout in seconds.
    #[arg(long, default_value_t = 7_200)]
    overall_timeout_seconds: u64,

    /// TERM-to-KILL cleanup grace in seconds.
    #[arg(long, default_value_t = 5)]
    shutdown_grace_seconds: u64,

    /// Maximum retained command output in bytes.
    #[arg(long, default_value_t = 256 * 1024)]
    output_limit_bytes: usize,

    /// Explicitly replace an existing output.
    #[arg(long)]
    replace: bool,
}

pub(crate) fn run(args: RebuildStaticPhpCliProvider) -> DynResult<()> {
    let target = RuntimeTargetTriple::new(&args.target)?;
    let reviewed = reviewed_static_php_cli_provider(&target)?;
    let tools = StaticPhpCliBootstrapTools::new(args.git, args.patch, args.composer, args.php)?;
    let inputs =
        StaticPhpCliBootstrapInputs::new(args.source_repository, args.micro_archive, args.output)?;
    let execution = StaticPhpCliBootstrapExecution::new(
        Duration::from_secs(args.command_timeout_seconds),
        Duration::from_secs(args.overall_timeout_seconds),
        Duration::from_secs(args.shutdown_grace_seconds),
        args.output_limit_bytes,
    )?;
    let publication = if args.replace {
        ProviderExecutablePublication::Replace
    } else {
        ProviderExecutablePublication::Create
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let output = runtime.block_on(bootstrap_reviewed_static_php_cli_provider(
        &reviewed,
        &tools,
        &inputs,
        &execution,
        publication,
    ))?;

    println!(
        "{}  {}",
        output.pin().executable_sha256(),
        output.path().display()
    );

    Ok(())
}
