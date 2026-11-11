//! `ripht runtime build`: a recipe and a finished provider run become a runtime
//! generation in the store.
//!
//! This module opens the inputs the store cannot derive (the recipe file, the
//! provider identity, the platform identity) and maps every refusal to a stable
//! error code. Assembly and publication are `RuntimeStore::build`.

use std::error::Error;
use std::fs;
#[cfg(feature = "test-support")]
use std::path::Path;
use std::time::Duration;

use ripht::advanced::build::{
    RuntimeAssemblyError, RuntimeBuildError, RuntimeGenerationBuild, StaticPhpCliPlatformExecution,
    StaticPhpCliPlatformInputs, StaticPhpCliPlatformTools, StaticPhpCliProbeExecution,
    StaticPhpCliProvider, collect_static_php_cli_platform_inputs, reviewed_static_php_cli_provider,
    static_php_cli_execution_target,
};
use ripht::advanced::runtime::RuntimeBundleError;
use ripht::build::RuntimeRecipe;
use ripht::runtime::ProviderPin;

use super::{Session, store_failure};
use crate::command_error;
use crate::runtime_args::BuildArgs;

type BuildFailure = RuntimeBuildError<RuntimeBundleError>;

/// Bounds for each platform-tool invocation that captures the compiler identity.
const PLATFORM_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const PLATFORM_TOOL_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const PLATFORM_TOOL_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;

impl Session {
    /// Builds the generation `args` describes and publishes it without selecting it.
    pub(super) fn build(&self, args: &BuildArgs) -> Result<(), Box<dyn Error>> {
        let recipe = self.read_recipe(args)?;
        let provider = self.open_provider(args)?;
        let platform = self.platform_inputs(&recipe, args)?;
        let scratch = std::env::temp_dir();
        let build = RuntimeGenerationBuild {
            recipe: &recipe,
            provider: &provider,
            platform: &platform,
            provider_output: &args.provider_output,
            license_export: &args.license_export,
            worker: &args.worker,
            scratch: &scratch,
            probe: StaticPhpCliProbeExecution::default(),
        };
        let outcome = self
            .store
            .build(&build, None)
            .map_err(|error| self.build_failure(&error))?;

        self.render_publication(&outcome, "built")
    }

    fn read_recipe(&self, args: &BuildArgs) -> Result<RuntimeRecipe, Box<dyn Error>> {
        let text = fs::read_to_string(&args.recipe).map_err(|error| {
            self.input_failure(
                "recipe_invalid",
                format!("cannot read recipe {}: {error}", args.recipe.display()),
            )
        })?;

        RuntimeRecipe::from_json(&text).map_err(|error| {
            self.input_failure(
                "recipe_invalid",
                format!("invalid recipe {}: {error}", args.recipe.display()),
            )
        })
    }

    /// Opens the provider executable against the pin it must match.
    fn open_provider(&self, args: &BuildArgs) -> Result<StaticPhpCliProvider, Box<dyn Error>> {
        let invalid = |message: String| self.input_failure("provider_invalid", message);

        StaticPhpCliProvider::open(&args.provider, self.provider_pin(args)?)
            .map_err(|error| invalid(error.to_string()))
    }

    /// The pin the provider must match: the reviewed pin for this host.
    ///
    /// A build with the `test-support` feature accepts `--provider-pin`, which
    /// replaces the reviewed pin so tests can use a fixture provider. No other
    /// build has that flag, so an operator cannot substitute a pin.
    #[cfg(feature = "test-support")]
    fn provider_pin(&self, args: &BuildArgs) -> Result<ProviderPin, Box<dyn Error>> {
        match &args.provider_pin {
            Some(path) => self.read_pin_override(path),
            None => self.reviewed_pin(),
        }
    }

    #[cfg(not(feature = "test-support"))]
    fn provider_pin(&self, _args: &BuildArgs) -> Result<ProviderPin, Box<dyn Error>> {
        self.reviewed_pin()
    }

    /// The pin the maintainers reviewed for this host's execution target.
    fn reviewed_pin(&self) -> Result<ProviderPin, Box<dyn Error>> {
        let invalid = |message: String| self.input_failure("provider_invalid", message);
        let target =
            static_php_cli_execution_target().map_err(|error| invalid(error.to_string()))?;

        Ok(reviewed_static_php_cli_provider(&target)
            .map_err(|error| invalid(error.to_string()))?
            .pin()
            .clone())
    }

    #[cfg(feature = "test-support")]
    fn read_pin_override(&self, path: &Path) -> Result<ProviderPin, Box<dyn Error>> {
        let invalid = |message: String| self.input_failure("provider_invalid", message);
        let text = fs::read_to_string(path).map_err(|error| {
            invalid(format!(
                "cannot read provider pin {}: {error}",
                path.display()
            ))
        })?;

        serde_json::from_str::<ProviderPin>(&text)
            .map_err(|error| invalid(format!("invalid provider pin {}: {error}", path.display())))
    }

    /// Captures the compiler and SDK identity the recipe's target needs.
    fn platform_inputs(
        &self,
        recipe: &RuntimeRecipe,
        args: &BuildArgs,
    ) -> Result<StaticPhpCliPlatformInputs, Box<dyn Error>> {
        let invalid = |message: String| self.input_failure("platform_invalid", message);
        let tools = match (recipe.target().os(), &args.sdk) {
            (Some("macos"), Some(sdk)) => StaticPhpCliPlatformTools::macos(&args.compiler, sdk),
            (Some("macos"), None) => {
                return Err(invalid("a macOS runtime needs --sdk".to_owned()));
            }
            (Some("linux"), None) => StaticPhpCliPlatformTools::linux(&args.compiler),
            (Some("linux"), Some(_)) => {
                return Err(invalid("--sdk applies to macOS runtimes only".to_owned()));
            }
            _ => {
                return Err(invalid(format!(
                    "no platform inputs for target {}",
                    recipe.target().triple()
                )));
            }
        }
        .map_err(|error| invalid(error.to_string()))?;
        let execution = StaticPhpCliPlatformExecution::new(
            PLATFORM_TOOL_TIMEOUT,
            PLATFORM_TOOL_SHUTDOWN_GRACE,
            PLATFORM_TOOL_OUTPUT_LIMIT_BYTES,
        )
        .map_err(|error| invalid(error.to_string()))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| invalid(error.to_string()))?;

        runtime
            .block_on(collect_static_php_cli_platform_inputs(
                recipe.target(),
                &tools,
                &execution,
            ))
            .map_err(|error| invalid(error.to_string()))
    }

    fn input_failure(&self, code: &'static str, message: String) -> Box<dyn Error> {
        command_error(self.json, self.label, code, None, message)
    }

    fn build_failure(&self, error: &BuildFailure) -> Box<dyn Error> {
        match error {
            RuntimeBuildError::Store(error) => store_failure(self.json, self.label, error),
            RuntimeBuildError::Assembly(error) => {
                self.input_failure(assembly_code(error), error.to_string())
            }
            error => self.input_failure("runtime_build_failed", error.to_string()),
        }
    }
}

/// The stable error code for a refusal to assemble a generation tree.
fn assembly_code(error: &RuntimeAssemblyError) -> &'static str {
    match error {
        RuntimeAssemblyError::Recipe(_) | RuntimeAssemblyError::RecipeJson(_) => "recipe_invalid",
        RuntimeAssemblyError::ProviderOutput(_) | RuntimeAssemblyError::BuildLock(_) => {
            "provider_output_invalid"
        }
        RuntimeAssemblyError::Prefix(_) => "prefix_invalid",
        RuntimeAssemblyError::WorkerMissing { .. }
        | RuntimeAssemblyError::WorkerNotRegular { .. }
        | RuntimeAssemblyError::WorkerNotExecutable { .. }
        | RuntimeAssemblyError::WorkerEmpty { .. } => "worker_invalid",
        RuntimeAssemblyError::Licenses(_) | RuntimeAssemblyError::LicenseJson(_) => {
            "license_invalid"
        }
        RuntimeAssemblyError::BuildLockJson(_)
        | RuntimeAssemblyError::ArtifactReference(_)
        | RuntimeAssemblyError::Profile(_)
        | RuntimeAssemblyError::ProfileJson(_)
        | RuntimeAssemblyError::BuildLockProfile(_)
        | RuntimeAssemblyError::Io { .. } => "runtime_build_failed",
        _ => "runtime_build_failed",
    }
}
