#![warn(missing_docs)]

//! PHP application discovery without starting the PHP engine.

mod composer;
mod config;
mod descriptor;
mod entrypoint;
mod environment;
mod error;
mod fingerprint;
mod plan;
mod project;
mod project_path;
mod redaction;
mod requirement;

use std::io;
use std::path::{Path, PathBuf};

pub use composer::{ComposerAutoload, ComposerProject, Psr0Root, Psr4Root, parse_composer};
pub use config::{
    ConfigBuilder, ConfigDirectory, ConfigError, ConfigKey, ConfigOrigin, ConfigOverrides,
    ConfigSource, ConfigSourceSite, PhpSelection, RiphtConfig, SourceLocation,
};
pub use descriptor::ProjectDescriptor;
pub use entrypoint::{
    ConsoleEntrypoint, EntrypointPolicy, Entrypoints, WebEntrypoint, discover_entrypoints,
};
pub use environment::{
    DotenvFile, DuplicateKeyPolicy, Environment, EnvironmentBuildError, EnvironmentBuilder,
    EnvironmentEntry, EnvironmentInputError, EnvironmentIssue, EnvironmentIssueKind,
    EnvironmentIssueSeverity, EnvironmentKey, EnvironmentPattern, EnvironmentSelection,
    EnvironmentSource, EnvironmentSourceSite, EnvironmentValue, EnvironmentView, VarError,
};
pub use error::DiscoveryError;
pub use fingerprint::DiscoveryFingerprint;
pub use plan::{ApplicationPlan, PlanError, RuntimeIdentity, SourceIdentity};
pub use project::{
    ComposerLocation, ComposerManifestMatch, ProjectCandidate, ProjectDiscovery, ProjectRoot,
    ProjectSelection, discover_from, locate_composer_from,
};
pub use project_path::ProjectPath;
pub use redaction::Redactor;
pub use requirement::{Requirement, RequirementScope};

/// A discovered PHP application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct App {
    descriptor: ProjectDescriptor,
}

impl App {
    /// Discovers a Composer project at or above the supplied directory.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self, DiscoveryError> {
        Self::discover_with(path.as_ref(), std::env::current_dir)
    }

    fn discover_with(
        path: &Path,
        current_directory: impl FnOnce() -> io::Result<PathBuf>,
    ) -> Result<Self, DiscoveryError> {
        let discovery = if path.is_absolute() {
            project::discover_absolute(path)?
        } else {
            let current_directory =
                current_directory().map_err(|source| DiscoveryError::ResolveCurrentDirectory {
                    path: Path::new(".").to_path_buf(),
                    source,
                })?;
            discover_from(&current_directory, Some(path))?
        };
        let search_directory = discovery.search_directory().to_path_buf();
        let descriptor = discovery
            .into_project()
            .ok_or(DiscoveryError::ProjectNotFound {
                path: search_directory,
            })?;

        Ok(Self { descriptor })
    }

    /// Returns the immutable discovered project metadata.
    pub fn descriptor(&self) -> &ProjectDescriptor {
        &self.descriptor
    }

    /// Moves the discovered project into an immutable application plan.
    pub fn into_plan(self, environment: Environment, runtime: RuntimeIdentity) -> ApplicationPlan {
        ApplicationPlan::new(self.descriptor, environment, runtime)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_discovery_does_not_resolve_the_process_directory() {
        let project = tempfile::tempdir().expect("project");
        std::fs::write(project.path().join("composer.json"), "{}").expect("manifest");

        let app = App::discover_with(project.path(), || {
            panic!("absolute discovery must not resolve the process directory")
        })
        .expect("app");

        assert_eq!(
            app.descriptor().root().path(),
            project.path().canonicalize().expect("canonical project")
        );
    }

    #[test]
    fn invalid_absolute_paths_are_project_path_failures() {
        let parent = tempfile::tempdir().expect("parent");
        let missing = parent.path().join("missing");

        assert!(matches!(
            App::discover_with(&missing, || {
                panic!("absolute discovery must not resolve the process directory")
            }),
            Err(DiscoveryError::ResolveProjectPath { path, .. }) if path == missing
        ));
    }
}
