use std::path::Path;

use thiserror::Error;

use crate::{
    ConsoleEntrypoint, EnvVars, ProjectDescriptor, ProjectRoot, RiphtConfig, WebEntrypoint,
};

/// An immutable identity for the PHP runtime selected by a host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeIdentity {
    php_version: String,
    fingerprint: String,
}

impl RuntimeIdentity {
    /// Validates the runtime version and fingerprint format.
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

    /// Returns the selected PHP version.
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the runtime content fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// An optional source-index identity captured for one project generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceIdentity {
    root: ProjectRoot,
    fingerprint: String,
    generation: u64,
}

impl SourceIdentity {
    /// Accepts an unprefixed BLAKE3 digest from a source index.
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

    /// Validates an indexed source identity's format without starting an indexer.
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

    /// Returns the canonical project root used by the source index.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the source-index fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Returns the index generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// A project-backed application's discovery-time facts before PHP starts.
///
/// Entrypoint targets are filesystem snapshots. A host must validate a mutable
/// path again before execution and construct a new plan after watch reload.
#[derive(Clone, Debug)]
pub struct ApplicationPlan {
    descriptor: ProjectDescriptor,
    env_vars: EnvVars,
    runtime: RuntimeIdentity,
    source: Option<SourceIdentity>,
    config: Option<RiphtConfig>,
}

impl ApplicationPlan {
    /// Captures validated project, environment-variable, and runtime facts.
    pub fn new(descriptor: ProjectDescriptor, env_vars: EnvVars, runtime: RuntimeIdentity) -> Self {
        Self {
            descriptor,
            env_vars,
            runtime,
            source: None,
            config: None,
        }
    }

    /// Attaches a source-index identity for the same canonical project root.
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

    /// Attaches configuration selected for this exact canonical project root.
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

    /// Returns the discovered Composer project metadata.
    pub fn descriptor(&self) -> &ProjectDescriptor {
        &self.descriptor
    }

    /// Returns the immutable effective environment variables and their provenance.
    pub fn env_vars(&self) -> &EnvVars {
        &self.env_vars
    }

    /// Returns the selected PHP runtime identity.
    pub fn runtime(&self) -> &RuntimeIdentity {
        &self.runtime
    }

    /// Returns a source-index identity when one was explicitly attached.
    pub fn source(&self) -> Option<&SourceIdentity> {
        self.source.as_ref()
    }

    /// Returns the matching immutable configuration when explicitly attached.
    pub fn config(&self) -> Option<&RiphtConfig> {
        self.config.as_ref()
    }

    /// Requires a structurally discovered console entrypoint.
    pub fn require_console(&self) -> Result<&ConsoleEntrypoint, PlanError> {
        self.descriptor
            .entrypoints()
            .console()
            .ok_or(PlanError::MissingConsoleEntrypoint)
    }

    /// Requires a structurally discovered web front controller.
    pub fn require_web(&self) -> Result<&WebEntrypoint, PlanError> {
        self.descriptor
            .entrypoints()
            .web()
            .ok_or(PlanError::MissingWebEntrypoint)
    }

    /// Returns the canonical project root.
    pub fn root(&self) -> &Path {
        self.descriptor.root().path()
    }
}

/// A failed application-plan identity or mode requirement.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum PlanError {
    /// The PHP version does not contain two or three decimal components.
    #[error("PHP version must contain two or three decimal components")]
    InvalidPhpVersion,
    /// The runtime fingerprint is not a supported content digest.
    #[error("runtime fingerprint must be sha256:<64 hex> or blake3:<64 hex>")]
    InvalidRuntimeFingerprint,
    /// The source fingerprint is not a supported content digest.
    #[error("source fingerprint must be blake3:<64 hex> or sha256:<64 hex>")]
    InvalidSourceFingerprint,
    /// A source-index generation must start at one.
    #[error("source generation must be positive")]
    InvalidSourceGeneration,
    /// The source index belongs to a different project root.
    #[error("source index root does not match the application project root")]
    SourceRootMismatch,
    /// The plan already has a source-index identity.
    #[error("application plan already has a source index identity")]
    SourceAlreadyAttached,
    /// The configuration belongs to a different canonical project root.
    #[error("configuration root does not match the application project root")]
    ConfigRootMismatch,
    /// The plan already has configuration attached.
    #[error("application plan already has configuration")]
    ConfigAlreadyAttached,
    /// The project has no discovered PHP console script.
    #[error("project has no discovered PHP console entrypoint")]
    MissingConsoleEntrypoint,
    /// The project has no discovered PHP web front controller.
    #[error("project has no discovered PHP web entrypoint")]
    MissingWebEntrypoint,
    /// Engine-start INI entries were given for a plan without configuration,
    /// which is what carries them.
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
