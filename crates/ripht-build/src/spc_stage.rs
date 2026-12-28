//! Turning a finished `static-php-cli` source build into a linkable PHP prefix.
//!
//! [`stage_static_php_cli_prefix`] runs the four post-compile steps in order:
//! reads `buildroot/build-manifest.json` and `downloads/.cache.json`, creates
//! the [`RuntimeBuildLock`], hashes the host C compiler (and macOS SDK), and
//! materializes the validated static PHP prefix with `lib/ripht-link-plan.json`.

use std::path::Path;

use ripht_runtime_manifest::ProviderPin;
use thiserror::Error;

use crate::platform::{
    StaticPhpCliPlatformError, StaticPhpCliPlatformExecution, StaticPhpCliPlatformTools,
    collect_static_php_cli_platform_inputs,
};
use crate::provider_output::{ProviderOutputError, source_build_lock};
use crate::spc_output::{StaticPhpCliOutputReadError, read_static_php_cli_output};
use crate::spc_prefix::{
    StaticPhpCliPrefix, StaticPhpCliPrefixError, materialize_static_php_cli_prefix,
};
use crate::{RuntimeBuildLock, RuntimeRecipe};

/// A staged static PHP prefix paired with the [`RuntimeBuildLock`] built from
/// the `static-php-cli` workspace.
pub struct StagedStaticPhpCliPrefix {
    /// Materialized static PHP prefix (`bin/`, `include/`, `lib/`, and link plan).
    pub prefix: StaticPhpCliPrefix,
    /// Resolved lockfile recording the build tool, artifacts, and static extensions.
    pub build_lock: RuntimeBuildLock,
}

/// Stages a completed `static-php-cli` source workspace into a new static PHP
/// prefix at `destination` (which must not already exist).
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

/// Errors returned when staging a finished `static-php-cli` workspace.
#[derive(Debug, Error)]
pub enum StaticPhpCliStageError {
    /// `static-php-cli` did not produce the expected build manifest or cache files.
    #[error(transparent)]
    Output(#[from] StaticPhpCliOutputReadError),
    /// The build output disagreed with the recipe or build tool pin.
    #[error(transparent)]
    Lock(#[from] ProviderOutputError),
    /// The host compiler or macOS SDK digests could not be collected.
    #[error(transparent)]
    Platform(#[from] StaticPhpCliPlatformError),
    /// The static PHP prefix could not be materialized or failed its runtime probe.
    #[error(transparent)]
    Prefix(#[from] StaticPhpCliPrefixError),
}
