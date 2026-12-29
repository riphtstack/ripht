#![warn(missing_docs)]

//! Discover PHP applications, load `ripht.toml` configuration, and layer `.env`
//! variables—all in pure Rust, without starting a PHP runtime.
//!
//! If you are building a CLI tool, local dev server, or host around a PHP
//! project, `ripht-app` handles everything you need to know about the project
//! before PHP ever boots:
//!
//! | Need | Start here | What it does |
//! |---|---|---|
//! | Inspect a Composer project | [`Project::discover`] | Walks up to `composer.json`, parses PSR-4 / PSR-0 / classmap / files autoload rules and requirements, detects web (`public/index.php`) and console (`artisan`, `bin/console`) entrypoints, and computes a [`DiscoveryFingerprint`]. |
//! | Load `ripht.toml` settings | [`Config`], [`ConfigBuilder`] | Merges defaults, `ripht.toml`, `RIPHT_*` env vars, CLI flags, and Rust overrides, plus `[php.ini]` startup directives—recording which layer won (`origin(key).winner()`) and every layer it replaced. |
//! | Layer `.env` variables | [`EnvVars`], [`EnvVarsBuilder`] | Stacks `.env` files and named in-memory layers without modifying the parent process environment. Records which layer set each value and redacts values in `Debug`. |
//! | Scrub secrets from logs | [`Redactor`] | Flags sensitive variable names (`DB_PASSWORD`, `API_KEY`, ...) and redacts credentials in URLs, HTTP headers, and `key=value` lines. |
//! | Pick a PHP build | [`PhpSelection::resolve`] | Resolves `RIPHT_PHP_BUILD`, `[php] build`, a per-user default, or the built-in PHP in precedence order. |
//! | Bundle pre-flight facts | [`ApplicationPlan`] | Combines a [`Project`], [`EnvVars`], [`RuntimeIdentity`], and an optional [`Config`] verified against the same canonical project root. |
//!
//! ## Two kinds of configuration
//!
//! Two kinds of settings meet in a Ripht app, and both can tell you which layer
//! supplied any value:
//!
//! - **`ripht.toml` ([`Config`])** configures Ripht itself: the public
//!   directory (`[app] public`), front controller (`[app] front_controller`),
//!   worker count (`[serve] workers`), listener address (`[serve] address`),
//!   connection, body and buffer limits (`[serve]`), trusted reverse proxies
//!   (`[serve.trusted_proxies]`), trace filters (`[serve.trace]`), build store
//!   (`[build] store`), pinned PHP build (`[php] build`), and startup INI
//!   directives (`[php.ini]`).
//! - **Environment variables ([`EnvVars`])** hold what your PHP code reads
//!   with `getenv()` or `$_ENV`, assembled from `.env` files and named layers
//!   without calling `std::env::set_var`.
//!
//! ## Quick start
//!
//! ```rust
//! use std::ffi::OsString;
//! use std::fs;
//! use std::path::Path;
//! use ripht_app::{ConfigBuilder, ConfigKey, EnvVars, Project, Redactor};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let dir = tempfile::tempdir()?;
//! fs::write(
//!     dir.path().join("composer.json"),
//!     r#"{"name": "acme/storefront", "autoload": {"psr-4": {"App\\": "src/"}}}"#,
//! )?;
//! fs::create_dir_all(dir.path().join("public"))?;
//! fs::write(dir.path().join("public/index.php"), "<?php echo 'hello';")?;
//! fs::write(dir.path().join("ripht.toml"), "[serve]\nworkers = 2\n")?;
//! fs::write(dir.path().join(".env"), "APP_ENV=local\nDB_PASSWORD=secret\n")?;
//!
//! // 1. Discover the Composer project and its entrypoints (no PHP required):
//! let project = Project::discover(dir.path())?;
//! assert_eq!(project.composer().package(), Some("acme/storefront"));
//! assert_eq!(
//!     project.entrypoints().web().unwrap().front_controller().declared(),
//!     Path::new("public/index.php")
//! );
//!
//! // 2. Load ripht.toml with RIPHT_* overrides and check where a value came from:
//! let config = ConfigBuilder::new(dir.path(), dir.path())
//!     .environment([(OsString::from("RIPHT_SERVE_WORKERS"), OsString::from("4"))])
//!     .build()?;
//! assert_eq!(config.workers().get(), 4);
//! assert_eq!(config.origin(ConfigKey::Workers).winner().to_string(), "RIPHT_SERVE_WORKERS");
//!
//! // 3. Layer .env + deployment overrides and inspect provenance:
//! let env_vars = EnvVars::builder()
//!     .dotenv(dir.path().join(".env"))
//!     .values("deploy", [("APP_ENV", "production")])
//!     .build()?;
//! assert_eq!(env_vars.var("APP_ENV")?, "production");
//! assert_eq!(env_vars.get("APP_ENV").unwrap().source().name(), "deploy");
//!
//! // 4. Redact secrets before logging:
//! let redactor = Redactor::default();
//! assert!(redactor.is_sensitive_key("DB_PASSWORD"));
//! assert_eq!(
//!     redactor.redact("mysql://root:secret@127.0.0.1/app"),
//!     "mysql://<redacted>@127.0.0.1/app"
//! );
//! # Ok(())
//! # }
//! ```

mod composer;
mod config;
mod entrypoint;
mod env_vars;
mod error;
mod fingerprint;
mod plan;
mod project;
mod project_path;
mod redaction;
mod requirement;

use std::io;
use std::path::{Path, PathBuf};

pub use composer::{ComposerAutoload, ComposerProject, PsrRoot, parse_composer};
pub use config::{
    Config, ConfigBuilder, ConfigDirectory, ConfigError, ConfigKey, ConfigOrigin, ConfigOverrides,
    ConfigSource, ConfigSourceSite, MAX_BODY_BYTES, PhpSelection, ServeLimits, SourceLocation,
    ValueError, parse_count, parse_duration, parse_network, parse_size,
};
pub use entrypoint::{
    ConsoleEntrypoint, EntrypointPolicy, Entrypoints, WebEntrypoint, discover_entrypoints,
};
pub use env_vars::{
    DotenvFile, DotenvProblem, EnvVar, EnvVarInputError, EnvVarKey, EnvVarSource, EnvVarValue,
    EnvVars, EnvVarsBuildError, EnvVarsBuilder, VarError,
};
pub use error::DiscoveryError;
pub use fingerprint::DiscoveryFingerprint;
pub use plan::{ApplicationPlan, PlanError, RuntimeIdentity};
pub use project::{ComposerLocation, ProjectRoot, locate_composer_from};
pub use project_path::ProjectPath;
pub use redaction::Redactor;
pub use requirement::{Requirement, RequirementScope};

/// Immutable metadata captured from a Composer project on disk.
///
/// `ripht_app::Project` is what is on disk; `ripht::App` is the application you
/// configure and run.
///
/// Produced by [`Project::discover`] or [`Project::at`], a `Project` bundles:
/// - the canonical project root directory ([`root`](Self::root)),
/// - parsed `composer.json` autoload maps and dependencies
///   ([`composer`](Self::composer)),
/// - auto-detected web and console PHP entrypoints
///   ([`entrypoints`](Self::entrypoints)), and
/// - a content fingerprint that changes when `composer.json` or an entrypoint
///   script changes ([`fingerprint`](Self::fingerprint)).
///
/// Promote a `Project` into an [`ApplicationPlan`] with [`Project::into_plan`]
/// once you have resolved [`EnvVars`] and a [`RuntimeIdentity`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Project {
    root: ProjectRoot,
    composer: ComposerProject,
    entrypoints: Entrypoints,
    fingerprint: DiscoveryFingerprint,
}

impl Project {
    pub(crate) fn read(root: ProjectRoot, composer: PathBuf) -> Result<Self, DiscoveryError> {
        let (composer, bytes) = ComposerProject::read(root.path(), composer)?;
        let entrypoints = entrypoint::discover_from_root(root.path(), &EntrypointPolicy::default());
        let fingerprint = DiscoveryFingerprint::calculate(&bytes, root.path(), &entrypoints);

        Ok(Self {
            root,
            composer,
            entrypoints,
            fingerprint,
        })
    }

    /// Finds a Composer project at or above `path` and parses its metadata and
    /// PHP entrypoints without starting the PHP engine.
    ///
    /// Walks upward from `path` until it finds a `composer.json` file. When
    /// `path` is relative, it is resolved against [`std::env::current_dir`];
    /// when `path` is absolute, the process working directory is not queried.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::fs;
    /// use std::path::Path;
    /// use ripht_app::Project;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// fs::write(
    ///     dir.path().join("composer.json"),
    ///     r#"{"name": "acme/blog", "require": {"php": "^8.4"}}"#,
    /// )?;
    /// fs::create_dir_all(dir.path().join("public"))?;
    /// fs::write(dir.path().join("public/index.php"), "<?php echo 'ok';")?;
    ///
    /// // Discovering from a subdirectory walks up to composer.json:
    /// let project = Project::discover(dir.path().join("public"))?;
    ///
    /// assert_eq!(project.composer().package(), Some("acme/blog"));
    /// assert_eq!(
    ///     project.entrypoints().web().unwrap().public_root().declared(),
    ///     Path::new("public")
    /// );
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`DiscoveryError::ProjectNotFound`] if no `composer.json` exists
    /// at or above `path`, or another [`DiscoveryError`] variant if `path`
    /// cannot be resolved, is not a directory, or `composer.json` is unreadable
    /// or invalid JSON.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self, DiscoveryError> {
        Self::discover_with(path.as_ref(), std::env::current_dir)
    }

    /// Reads the Composer project whose root is `root`.
    ///
    /// Unlike [`Project::discover`], this never looks above `root`.
    ///
    /// # Errors
    ///
    /// Returns [`DiscoveryError::ReadComposer`] if `root` holds no readable
    /// `composer.json`, or another [`DiscoveryError`] variant if `root` is not a
    /// directory or its `composer.json` is invalid JSON.
    pub fn at(root: impl AsRef<Path>) -> Result<Self, DiscoveryError> {
        let root = ProjectRoot::try_from_path(root.as_ref())?;
        let composer = root.path().join(project::COMPOSER_FILE);

        Self::read(root, composer)
    }

    fn discover_with(
        path: &Path,
        current_directory: impl FnOnce() -> io::Result<PathBuf>,
    ) -> Result<Self, DiscoveryError> {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            current_directory()
                .map_err(DiscoveryError::ResolveCurrentDirectory)?
                .join(path)
        };

        project::read_project_from(&path)
    }

    /// Returns the canonical directory containing `composer.json`.
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// Returns the parsed `composer.json` metadata, including autoload rules
    /// and package requirements.
    pub fn composer(&self) -> &ComposerProject {
        &self.composer
    }

    /// Returns the console script and web front controller discovered under
    /// the project root using the default [`EntrypointPolicy`].
    pub fn entrypoints(&self) -> &Entrypoints {
        &self.entrypoints
    }

    /// Returns the SHA-256 fingerprint of `composer.json` and the discovered
    /// entrypoints.
    ///
    /// Because the digest excludes the absolute directory path, identical
    /// checkouts in different locations have the same fingerprint.
    pub fn fingerprint(&self) -> &DiscoveryFingerprint {
        &self.fingerprint
    }

    /// Bundles this discovered project with resolved [`EnvVars`] and a
    /// [`RuntimeIdentity`] into an [`ApplicationPlan`].
    ///
    /// Attach a [`Config`] afterward with [`ApplicationPlan::with_config`].
    pub fn into_plan(self, env_vars: EnvVars, runtime: RuntimeIdentity) -> ApplicationPlan {
        ApplicationPlan::new(self, env_vars, runtime)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_discovery_does_not_resolve_the_process_directory() {
        let project = tempfile::tempdir().expect("project");
        std::fs::write(project.path().join("composer.json"), "{}").expect("manifest");

        let discovered = Project::discover_with(project.path(), || {
            panic!("absolute discovery must not resolve the process directory")
        })
        .expect("project");

        assert_eq!(
            discovered.root().path(),
            project.path().canonicalize().expect("canonical project")
        );
    }

    #[test]
    fn relative_paths_resolve_against_the_current_directory() {
        let parent = tempfile::tempdir().expect("parent");
        let root = parent.path().join("project");
        std::fs::create_dir(&root).expect("project");
        std::fs::write(root.join("composer.json"), "{}").expect("manifest");
        let expected = root.canonicalize().expect("canonical project");

        for (current, path) in [(parent.path(), "project"), (root.as_path(), "")] {
            let discovered = Project::discover_with(Path::new(path), || Ok(current.to_path_buf()))
                .expect("project");

            assert_eq!(discovered.root().path(), expected);
        }
    }

    #[test]
    fn invalid_absolute_paths_are_project_path_failures() {
        let parent = tempfile::tempdir().expect("parent");
        let missing = parent.path().join("missing");

        assert!(matches!(
            Project::discover_with(&missing, || {
                panic!("absolute discovery must not resolve the process directory")
            }),
            Err(DiscoveryError::ResolveProjectPath { path, .. }) if path == missing
        ));
    }
}
