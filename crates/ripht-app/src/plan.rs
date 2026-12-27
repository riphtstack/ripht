//! Pre-flight application plans combining discovered project metadata,
//! environment variables, PHP runtime identity, and optional configuration.

use std::path::Path;

use thiserror::Error;

use crate::{
    ConsoleEntrypoint, EnvVars, ProjectDescriptor, ProjectRoot, RiphtConfig, WebEntrypoint,
};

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
        if !valid_php_version(&php_version) {
            return Err(PlanError::InvalidPhpVersion);
        }

        let mut fingerprint = fingerprint.into();
        if !valid_fingerprint(&fingerprint, "sha256") && !valid_fingerprint(&fingerprint, "blake3")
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

/// Identifies a specific indexed snapshot of a project's PHP source tree.
///
/// Attach one to an [`ApplicationPlan`] via [`ApplicationPlan::with_source`]
/// when a watcher or source indexer tracks file generations alongside the plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceIdentity {
    root: ProjectRoot,
    fingerprint: String,
    generation: u64,
}

impl SourceIdentity {
    /// Creates a source identity from a raw 64-character hex BLAKE3 digest
    /// (without the `"blake3:"` prefix) and a positive `generation` counter.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::InvalidSourceFingerprint`] if `digest` is not 64
    /// hexadecimal characters, or [`PlanError::InvalidSourceGeneration`] if
    /// `generation == 0`.
    pub fn from_blake3(
        root: ProjectRoot,
        digest: &str,
        generation: u64,
    ) -> Result<Self, PlanError> {
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(PlanError::InvalidSourceFingerprint);
        }

        Self::new(root, format!("blake3:{digest}"), generation)
    }

    /// Validates a prefixed source fingerprint (`blake3:<64 hex>` or
    /// `sha256:<64 hex>`) and a positive `generation` counter.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::InvalidSourceFingerprint`] or
    /// [`PlanError::InvalidSourceGeneration`] on invalid input.
    pub fn new(
        root: ProjectRoot,
        fingerprint: impl Into<String>,
        generation: u64,
    ) -> Result<Self, PlanError> {
        let mut fingerprint = fingerprint.into();
        if !valid_fingerprint(&fingerprint, "blake3") && !valid_fingerprint(&fingerprint, "sha256")
        {
            return Err(PlanError::InvalidSourceFingerprint);
        }
        fingerprint.make_ascii_lowercase();
        if generation == 0 {
            return Err(PlanError::InvalidSourceGeneration);
        }

        Ok(Self {
            root,
            fingerprint,
            generation,
        })
    }

    /// Returns the canonical project root covered by this source snapshot.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the lowercase prefixed source digest (`blake3:...` or `sha256:...`).
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Returns the positive generation counter (starting at `1`).
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Everything known about a PHP application before starting the PHP engine.
///
/// An `ApplicationPlan` bundles a discovered [`ProjectDescriptor`], layered
/// [`EnvVars`], and a [`RuntimeIdentity`], plus optional [`RiphtConfig`] and
/// [`SourceIdentity`] checked against the exact same canonical project root.
///
/// Entrypoint paths inside the plan are snapshots from discovery time. If
/// project files can change on disk (for example, during watch mode),
/// re-validate mutable paths before execution and build a fresh plan on reload.
///
/// # Examples
///
/// ```rust
/// use std::fs;
/// use ripht_app::{App, ConfigBuilder, EnvVars, RuntimeIdentity};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = tempfile::tempdir()?;
/// fs::write(dir.path().join("composer.json"), r#"{"name":"acme/shop"}"#)?;
/// fs::create_dir_all(dir.path().join("public"))?;
/// fs::write(dir.path().join("public/index.php"), "<?php echo 'ok';")?;
///
/// let app = App::discover(dir.path())?;
/// let env_vars = EnvVars::builder()
///     .values("defaults", [("APP_ENV", "production")])
///     .build()?;
/// let runtime = RuntimeIdentity::new("8.4.29", format!("sha256:{}", "a".repeat(64)))?;
/// let config = ConfigBuilder::new(dir.path(), dir.path()).build()?;
///
/// let plan = app.into_plan(env_vars, runtime).with_config(config)?;
/// assert_eq!(plan.require_web()?.public_root().declared().to_str(), Some("public"));
/// assert_eq!(plan.env_vars().var("APP_ENV")?, "production");
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct ApplicationPlan {
    descriptor: ProjectDescriptor,
    env_vars: EnvVars,
    runtime: RuntimeIdentity,
    source: Option<SourceIdentity>,
    config: Option<RiphtConfig>,
}

impl ApplicationPlan {
    /// Creates a new plan from discovered project metadata, resolved
    /// environment variables, and the selected PHP runtime identity.
    pub fn new(descriptor: ProjectDescriptor, env_vars: EnvVars, runtime: RuntimeIdentity) -> Self {
        Self {
            descriptor,
            env_vars,
            runtime,
            source: None,
            config: None,
        }
    }

    /// Attaches a [`SourceIdentity`] for the same canonical project root.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::SourceAlreadyAttached`] if a source identity was
    /// already attached, or [`PlanError::SourceRootMismatch`] if `source`
    /// belongs to a different project directory.
    pub fn with_source(mut self, source: SourceIdentity) -> Result<Self, PlanError> {
        if self.source.is_some() {
            return Err(PlanError::SourceAlreadyAttached);
        }
        if source.root != *self.descriptor.root() {
            return Err(PlanError::SourceRootMismatch);
        }

        self.source = Some(source);

        Ok(self)
    }

    /// Attaches a [`RiphtConfig`] loaded for the same canonical project root.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::ConfigAlreadyAttached`] if configuration was
    /// already attached, or [`PlanError::ConfigRootMismatch`] if
    /// `config.app_root()` does not match this plan's project root.
    pub fn with_config(mut self, config: RiphtConfig) -> Result<Self, PlanError> {
        if self.config.is_some() {
            return Err(PlanError::ConfigAlreadyAttached);
        }
        if config.app_root() != self.descriptor.root().path() {
            return Err(PlanError::ConfigRootMismatch);
        }

        self.config = Some(config);

        Ok(self)
    }

    /// Returns the discovered Composer project metadata and entrypoints.
    pub fn descriptor(&self) -> &ProjectDescriptor {
        &self.descriptor
    }

    /// Returns the layered environment variables and their source history.
    pub fn env_vars(&self) -> &EnvVars {
        &self.env_vars
    }

    /// Returns the selected PHP runtime identity.
    pub fn runtime(&self) -> &RuntimeIdentity {
        &self.runtime
    }

    /// Returns the attached source-index identity, if one was provided via
    /// [`with_source`](Self::with_source).
    pub fn source(&self) -> Option<&SourceIdentity> {
        self.source.as_ref()
    }

    /// Returns the attached `ripht.toml` configuration, if one was provided
    /// via [`with_config`](Self::with_config).
    pub fn config(&self) -> Option<&RiphtConfig> {
        self.config.as_ref()
    }

    /// Returns the discovered PHP console script, or an error if the project
    /// does not have one.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::MissingConsoleEntrypoint`] when no console script
    /// was discovered.
    pub fn require_console(&self) -> Result<&ConsoleEntrypoint, PlanError> {
        self.descriptor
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
    pub fn require_web(&self) -> Result<&WebEntrypoint, PlanError> {
        self.descriptor
            .entrypoints()
            .web()
            .ok_or(PlanError::MissingWebEntrypoint)
    }

    /// Returns the canonical project root directory.
    pub fn root(&self) -> &Path {
        self.descriptor.root().path()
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
    /// The source fingerprint was not `blake3:<64 hex>` or `sha256:<64 hex>`.
    #[error("source fingerprint must be blake3:<64 hex> or sha256:<64 hex>")]
    InvalidSourceFingerprint,
    /// The source-index generation was `0`; generations start at `1`.
    #[error("source generation must be positive")]
    InvalidSourceGeneration,
    /// The attached [`SourceIdentity`] points to a different project root than
    /// the plan's [`ProjectDescriptor`].
    #[error("source index root does not match the application project root")]
    SourceRootMismatch,
    /// [`ApplicationPlan::with_source`] was called more than once.
    #[error("application plan already has a source index identity")]
    SourceAlreadyAttached,
    /// The attached [`RiphtConfig`] points to a different canonical project
    /// root than the plan's [`ProjectDescriptor`].
    #[error("configuration root does not match the application project root")]
    ConfigRootMismatch,
    /// [`ApplicationPlan::with_config`] was called more than once.
    #[error("application plan already has configuration")]
    ConfigAlreadyAttached,
    /// [`ApplicationPlan::require_console`] was called on a project with no
    /// discovered console script.
    #[error("project has no discovered PHP console entrypoint")]
    MissingConsoleEntrypoint,
    /// [`ApplicationPlan::require_web`] was called on a project with no
    /// discovered web front controller.
    #[error("project has no discovered PHP web entrypoint")]
    MissingWebEntrypoint,
    /// Startup PHP INI entries were supplied for a plan that has no
    /// [`RiphtConfig`] attached to carry them.
    #[error("engine-start INI entries need the application's configuration loaded into the plan")]
    PhpIniWithoutConfig,
}

fn valid_php_version(version: &str) -> bool {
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

    components.next().is_none_or(valid_patch_component) && components.next().is_none()
}

/// A patch number, optionally followed by PHP's own prerelease suffix (`0beta3`, `0RC1`).
fn valid_patch_component(component: &str) -> bool {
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

fn valid_fingerprint(value: &str, algorithm: &str) -> bool {
    let Some(digest) = value
        .strip_prefix(algorithm)
        .and_then(|rest| rest.strip_prefix(':'))
    else {
        return false;
    };

    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}
