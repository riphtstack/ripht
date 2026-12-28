//! Pre-flight application plans combining discovered project metadata,
//! environment variables, PHP runtime identity, and optional configuration.

use std::path::Path;

use thiserror::Error;

use crate::{Config, ConsoleEntrypoint, EnvVars, Project, WebEntrypoint};

/// Identifies the PHP build selected to run an application.
///
/// Pairs a validated PHP version string (such as `"8.4.29"`, `"8.5"`, or
/// `"8.6.0RC1"`) with a content digest (`sha256:<64 hex>` or
/// `blake3:<64 hex>`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeIdentity {
    php_version: String,
    fingerprint: String,
}

impl RuntimeIdentity {
    /// Validates a PHP version string and content fingerprint.
    ///
    /// `php_version` must have two or three decimal components with a nonzero
    /// major version (for example, `"8.4"`, `"8.5.14"`, or `"8.6.0beta3"`).
    /// `fingerprint` must be `sha256:<64 hex chars>` or `blake3:<64 hex chars>`
    /// and is normalized to lowercase.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::InvalidPhpVersion`] or
    /// [`PlanError::InvalidRuntimeFingerprint`] if either argument does not
    /// match the expected format.
    pub fn new(
        php_version: impl Into<String>,
        fingerprint: impl Into<String>,
    ) -> Result<Self, PlanError> {
        let php_version = php_version.into();
        if !is_valid_php_version(&php_version) {
            return Err(PlanError::InvalidPhpVersion);
        }

        let mut fingerprint = fingerprint.into();
        if !is_valid_fingerprint(&fingerprint, "sha256")
            && !is_valid_fingerprint(&fingerprint, "blake3")
        {
            return Err(PlanError::InvalidRuntimeFingerprint);
        }
        fingerprint.make_ascii_lowercase();

        Ok(Self {
            php_version,
            fingerprint,
        })
    }

    /// Returns the validated PHP version string (for example, `"8.4.29"`).
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the lowercase content fingerprint (for example,
    /// `"sha256:..."` or `"blake3:..."`).
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// Everything known about a PHP application before starting the PHP engine.
///
/// An `ApplicationPlan` bundles a discovered [`Project`], layered
/// [`EnvVars`], and a [`RuntimeIdentity`], plus an optional [`Config`]
/// checked against the exact same canonical project root.
///
/// Entrypoint paths inside the plan are snapshots from discovery time. If
/// project files can change on disk (for example, during watch mode),
/// re-validate mutable paths before execution and build a fresh plan on reload.
///
/// # Examples
///
/// ```rust
/// use std::fs;
/// use ripht_app::{ConfigBuilder, EnvVars, Project, RuntimeIdentity};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = tempfile::tempdir()?;
/// fs::write(dir.path().join("composer.json"), r#"{"name":"acme/shop"}"#)?;
/// fs::create_dir_all(dir.path().join("public"))?;
/// fs::write(dir.path().join("public/index.php"), "<?php echo 'ok';")?;
///
/// let project = Project::discover(dir.path())?;
/// let env_vars = EnvVars::builder()
///     .values("defaults", [("APP_ENV", "production")])
///     .build()?;
/// let runtime = RuntimeIdentity::new("8.4.29", format!("sha256:{}", "a".repeat(64)))?;
/// let config = ConfigBuilder::new(dir.path(), dir.path()).build()?;
///
/// let plan = project.into_plan(env_vars, runtime).with_config(config)?;
/// assert_eq!(plan.web_entrypoint()?.public_root().declared().to_str(), Some("public"));
/// assert_eq!(plan.env_vars().var("APP_ENV")?, "production");
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct ApplicationPlan {
    project: Project,
    env_vars: EnvVars,
    runtime: RuntimeIdentity,
    config: Option<Config>,
}

impl ApplicationPlan {
    pub(crate) fn new(project: Project, env_vars: EnvVars, runtime: RuntimeIdentity) -> Self {
        Self {
            project,
            env_vars,
            runtime,
            config: None,
        }
    }

    /// Attaches a [`Config`] loaded for the same canonical project root.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::ConfigAlreadyAttached`] if configuration was
    /// already attached, or [`PlanError::ConfigRootMismatch`] if
    /// `config.app_root()` does not match this plan's project root.
    pub fn with_config(mut self, config: Config) -> Result<Self, PlanError> {
        if self.config.is_some() {
            return Err(PlanError::ConfigAlreadyAttached);
        }
        if config.app_root() != self.project.root().path() {
            return Err(PlanError::ConfigRootMismatch);
        }

        self.config = Some(config);

        Ok(self)
    }

    /// Returns the discovered Composer project metadata and entrypoints.
    pub fn project(&self) -> &Project {
        &self.project
    }

    /// Returns the layered environment variables and their source history.
    pub fn env_vars(&self) -> &EnvVars {
        &self.env_vars
    }

    /// Returns the selected PHP runtime identity.
    pub fn runtime(&self) -> &RuntimeIdentity {
        &self.runtime
    }

    /// Returns the attached `ripht.toml` configuration, if one was provided
    /// via [`with_config`](Self::with_config).
    pub fn config(&self) -> Option<&Config> {
        self.config.as_ref()
    }

    /// Returns the discovered PHP console script, or an error if the project
    /// does not have one.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::MissingConsoleEntrypoint`] when no console script
    /// was discovered.
    pub fn console_entrypoint(&self) -> Result<&ConsoleEntrypoint, PlanError> {
        self.project
            .entrypoints()
            .console()
            .ok_or(PlanError::MissingConsoleEntrypoint)
    }

    /// Returns the discovered web public directory and `index.php` front
    /// controller, or an error if the project does not have one.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::MissingWebEntrypoint`] when no web entrypoint was
    /// discovered.
    pub fn web_entrypoint(&self) -> Result<&WebEntrypoint, PlanError> {
        self.project
            .entrypoints()
            .web()
            .ok_or(PlanError::MissingWebEntrypoint)
    }

    /// Returns the canonical project root directory.
    pub fn root(&self) -> &Path {
        self.project.root().path()
    }
}

/// An error returned when validating or assembling an [`ApplicationPlan`].
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum PlanError {
    /// The PHP version string was not two or three decimal components with a
    /// nonzero major version (optionally followed by an `alpha`, `beta`, or
    /// `RC` prerelease tag).
    #[error("PHP version must contain two or three decimal components")]
    InvalidPhpVersion,
    /// The runtime fingerprint was not `sha256:<64 hex>` or `blake3:<64 hex>`.
    #[error("runtime fingerprint must be sha256:<64 hex> or blake3:<64 hex>")]
    InvalidRuntimeFingerprint,
    /// The attached [`Config`] points to a different canonical project
    /// root than the plan's [`Project`].
    #[error("configuration root does not match the application project root")]
    ConfigRootMismatch,
    /// [`ApplicationPlan::with_config`] was called more than once.
    #[error("application plan already has configuration")]
    ConfigAlreadyAttached,
    /// [`ApplicationPlan::console_entrypoint`] was called on a project with no
    /// discovered console script.
    #[error("project has no discovered PHP console entrypoint")]
    MissingConsoleEntrypoint,
    /// [`ApplicationPlan::web_entrypoint`] was called on a project with no
    /// discovered web front controller.
    #[error("project has no discovered PHP web entrypoint")]
    MissingWebEntrypoint,
    /// Startup PHP INI entries were supplied for a plan that has no
    /// [`Config`] attached to carry them.
    #[error("engine-start INI entries need the application's configuration loaded into the plan")]
    PhpIniWithoutConfig,
}

fn is_valid_php_version(version: &str) -> bool {
    let mut components = version.split('.');
    let Some(major) = components.next().and_then(parse_version_component) else {
        return false;
    };
    let Some(_) = components.next().and_then(parse_version_component) else {
        return false;
    };
    if major == 0 {
        return false;
    }

    components.next().is_none_or(is_valid_patch_component) && components.next().is_none()
}

/// A patch number, optionally followed by PHP's own prerelease suffix (`0beta3`, `0RC1`).
fn is_valid_patch_component(component: &str) -> bool {
    let digits = component.bytes().take_while(u8::is_ascii_digit).count();
    let (number, suffix) = component.split_at(digits);

    parse_version_component(number).is_some()
        && (suffix.is_empty()
            || ["alpha", "beta", "RC"].iter().any(|stage| {
                suffix
                    .strip_prefix(stage)
                    .and_then(parse_version_component)
                    .is_some_and(|serial| serial > 0)
            }))
}

fn parse_version_component(component: &str) -> Option<u32> {
    if component.is_empty()
        || (component.len() > 1 && component.starts_with('0'))
        || !component.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    component.parse().ok()
}

fn is_valid_fingerprint(value: &str, algorithm: &str) -> bool {
    let Some(digest) = value
        .strip_prefix(algorithm)
        .and_then(|rest| rest.strip_prefix(':'))
    else {
        return false;
    };

    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}
