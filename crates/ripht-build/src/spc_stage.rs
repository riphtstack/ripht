use std::path::Path;

use ripht_runtime_manifest::ProviderPin;
use thiserror::Error;

use crate::{
    ProviderOutputError, RuntimeBuildLock, RuntimeRecipe, StaticPhpCliOutputReadError,
    StaticPhpCliPlatformError, StaticPhpCliPlatformExecution, StaticPhpCliPlatformTools,
    StaticPhpCliPrefix, StaticPhpCliPrefixError, collect_static_php_cli_platform_inputs,
    materialize_static_php_cli_prefix, read_static_php_cli_output, source_build_lock,
};

/// The materialized PHP prefix and the exact inputs used to produce it.
pub struct StagedStaticPhpCliPrefix {
    /// Prefix carrying the validated static link plan.
    pub prefix: StaticPhpCliPrefix,
    /// Locked provider, artifacts, and PHP extensions.
    pub build_lock: RuntimeBuildLock,
}

/// Stages a completed StaticPHP source build into a new prefix directory.
pub async fn stage_static_php_cli_prefix(
    recipe: &RuntimeRecipe,
    workspace: &Path,
    destination: &Path,
    provider: ProviderPin,
    tools: &StaticPhpCliPlatformTools,
    execution: &StaticPhpCliPlatformExecution,
) -> Result<StagedStaticPhpCliPrefix, StaticPhpCliStageError> {
    let output = read_static_php_cli_output(recipe, workspace)?;
    let build_lock = source_build_lock(recipe, output, provider)?;
    let platform =
        collect_static_php_cli_platform_inputs(recipe.target(), tools, execution).await?;
    let prefix =
        materialize_static_php_cli_prefix(recipe, &build_lock, workspace, destination, &platform)?;

    Ok(StagedStaticPhpCliPrefix { prefix, build_lock })
}

/// A completed StaticPHP workspace could not be staged.
#[derive(Debug, Error)]
pub enum StaticPhpCliStageError {
    /// StaticPHP did not produce the expected files and build metadata.
    #[error(transparent)]
    Output(#[from] StaticPhpCliOutputReadError),
    /// The build's output disagrees with its recipe or provider.
    #[error(transparent)]
    Lock(#[from] ProviderOutputError),
    /// The platform's linker inputs could not be determined.
    #[error(transparent)]
    Platform(#[from] StaticPhpCliPlatformError),
    /// The prefix could not be written or validated.
    #[error(transparent)]
    Prefix(#[from] StaticPhpCliPrefixError),
}
