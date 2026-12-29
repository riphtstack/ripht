//! `ripht use` and `ripht remove` on macOS and Linux.
//!
//! - **`ripht use`** with no arguments reports the currently active PHP build
//!   and where it came from (`RIPHT_PHP_BUILD`, project `ripht.toml`, global
//!   default, or built-in).
//! - **`ripht use <PHP>`** installs the requested release if missing (or
//!   replaces a build staged by an older Ripht), probes its worker with
//!   `run -n -r 'echo PHP_VERSION;'`, and pins `[php] build` in the project's
//!   `ripht.toml` (also wiring `.cargo/config.toml` when inside a Cargo
//!   workspace)—or updates the global default when `--global` is set.
//! - **`ripht remove <NAME>`** refuses to remove a build pinned by the current
//!   project or set as the global default.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::error::Error;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use crate::build_args::{SelectionSource, UseReport};
use processkit::{Command, JobRunner, Outcome, OutputBufferPolicy, ProcessRunner};
use ripht::PhpBuild;
use ripht::advanced::build::{BuildLease, PhpRelease};
use ripht::build::{BuildId, BuildName, BuildSelection};
use ripht::config::PhpSelection;
use ripht::execution::PHP_VERSION;
use ripht::runtime::RuntimeProfile;
use ripht_runtime_manifest::{PHP_SECURITY_FLOOR, resolve_build_name};
use toml_edit::Item;

use super::{RemovedBuildReport, Session, StoreError};
use crate::locations::store_without_option;
use crate::made_by::php_branch;
use crate::problem::{CliProblemCode, Problem, ProblemCode, Source, shell_text};
use crate::project::{
    cargo, lock_project, project_document, project_file, project_target, set_project_build,
};
use crate::unusable_build::{UnusableBuild, store_from_option, use_by_default, use_here};

impl Session {
    pub(super) fn ensure_project_selection(&self) -> Result<(), Box<dyn Error>> {
        if let Some(file) = self.config.as_ref().and_then(project_file) {
            cargo::workspace(&file).map_err(|error| {
                self.problem(
                    Some(crate::problem::ProblemPhase::Config),
                    Problem::reported(
                        CliProblemCode::ConfigWriteFailed,
                        format!("Ripht could not connect Cargo to '{}'.", file.display()),
                    )
                    .external(Source::Cargo, error),
                )
            })?;
        }
        Ok(())
    }

    pub(crate) fn use_build(
        &self,
        requested: Option<&str>,
        global: bool,
    ) -> Result<(), Box<dyn Error>> {
        let Some(requested) = requested else {
            return self.show_build();
        };
        let name = self.parse_name(requested)?;
        let build = match self.lease_usable(&name) {
            Ok(build) => build,
            Err(
                UnusableBuild::NotInstalled { .. }
                | UnusableBuild::MadeByOlderRipht { .. }
                | UnusableBuild::Damaged(_),
            ) if self.install_requested_php(requested)? => self
                .lease_usable(&name)
                .map_err(|unusable| self.unusable(&name, unusable))?,
            Err(unusable) => return Err(self.unusable(&name, unusable)),
        };
        self.select_build(&name, &build, global)
    }

    /// Leases the build `name` once its files are checked.
    pub(super) fn lease_usable(
        &self,
        name: &BuildName,
    ) -> Result<(BuildLease, PhpBuild), UnusableBuild> {
        let store = self.store.root();
        let lease = self
            .store
            .lease_named(name)
            .map_err(|error| UnusableBuild::from_store(store, &error))?;
        UnusableBuild::ensure_made_by_this_ripht(store, lease.path())?;
        let build = PhpBuild::open(lease.path())
            .map_err(|error| UnusableBuild::from_build(store, &error))?;
        Ok((lease, build))
    }

    pub(super) fn select_installed_build(
        &self,
        name: &BuildName,
        expected: &BuildId,
    ) -> Result<(), Box<dyn Error>> {
        let build = self
            .lease_usable(name)
            .map_err(|unusable| self.unusable(name, unusable))?;
        if build.0.build_id() != expected {
            return Err(self.fail(&StoreError::BuildChanged { name: name.clone() }));
        }
        self.select_build(name, &build, false)
    }

    fn select_build(
        &self,
        name: &BuildName,
        (lease, build): &(BuildLease, PhpBuild),
        global: bool,
    ) -> Result<(), Box<dyn Error>> {
        let version = build.metadata().php_version();
        probe_worker(lease, version)
            .map_err(|error| self.problem(Some(crate::problem::ProblemPhase::Probe), *error))?;
        let project = if global {
            None
        } else {
            self.config.as_ref().and_then(project_file)
        };
        let default = if let Some(file) = project.as_deref() {
            let default = self.read_default()?;
            let pin = if PhpRelease::parse(&format!("{name}.0")).is_some() {
                version
            } else {
                name.as_str()
            };
            cargo::reference(file).map_err(|error| {
                self.problem(
                    Some(crate::problem::ProblemPhase::Config),
                    Problem::reported(
                        CliProblemCode::ConfigWriteFailed,
                        format!("Ripht could not connect Cargo to '{}'.", file.display()),
                    )
                    .debug(error),
                )
            })?;
            set_project_build(file, pin).map_err(|error| {
                self.problem(
                    Some(crate::problem::ProblemPhase::Config),
                    Problem::io(
                        CliProblemCode::ConfigWriteFailed,
                        format!("Ripht could not save '{}'.", file.display()),
                        &error,
                    ),
                )
            })?;
            default
        } else {
            Some(
                self.store_to_change()
                    .select_named(name, lease.build_id())
                    .map_err(|error| self.fail(&error))?,
            )
        };

        self.render_selection(
            version,
            Some(lease),
            project.as_deref(),
            if project.is_some() {
                SelectionSource::Project
            } else {
                SelectionSource::Global
            },
            default.as_ref(),
            true,
        )
    }

    pub(crate) fn remove(&self, requested: &str) -> Result<(), Box<dyn Error>> {
        let name = self.parse_name(requested)?;
        let project = self.config.as_ref().and_then(project_file).map(|file| {
            let target = project_target(&file).map_err(|error| self.project_error(&file, error))?;
            let directory = lock_project(&target, false).map_err(|error| self.project_error(&file, error))?;
            let (document, _) = project_document(&target).map_err(|error| self.project_error(&file, error))?;
            if let Some(pin) = document.get("php").and_then(Item::as_table_like)
                .and_then(|php| php.get("build")).and_then(Item::as_str)
                && is_pinned(&self.store.named_builds().map_err(|error| self.fail(&error))?, pin, &name) {
                let config = self.config.as_ref().expect("project session");
                let problem = Problem::reported(
                    CliProblemCode::BuildInUse,
                    format!("PHP build {name} is pinned in {}. Select another build there before removing it.", file.display()),
                );
                return Err(self.problem(None, match self.php_instead_of(&name) {
                    Some(php) => problem.next(use_here(config, &php)),
                    None => problem,
                }));
            }
            Ok(directory)
        }).transpose()?;
        let id = self.store_to_change().remove_name(&name).map_err(|error| match error {
            StoreError::BuildIsDefault { .. } => {
                let problem = Problem::reported(
                    ProblemCode::Library(error.code()),
                    format!("PHP build {name} is the default in this store. Select another build before removing it."),
                );
                let config = self.config.as_ref().expect("project session");
                self.problem(
                    None,
                    match self.php_instead_of(&name) {
                        Some(php) => problem.next(use_by_default(config, &php)),
                        None => problem,
                    },
                )
            }
            _ => self.fail(&error),
        })?;
        drop(project);
        self.render(
            &RemovedBuildReport {
                name: name.as_str(),
                build_id: id.as_str(),
            },
            &format!("Removed {name}."),
            None,
        )
    }

    /// What `ripht use` can take in place of the build `name`: the newest PHP
    /// among the other builds, or a branch that Ripht downloads.
    fn php_instead_of(&self, name: &BuildName) -> Option<String> {
        let mut others = self.store.named_builds().ok()?;
        others.remove(name);
        let mut others = others.into_keys().collect::<Vec<_>>();
        others.sort_by_key(|other| Reverse(PhpRelease::parse(other.as_str())));
        let installed = others
            .into_iter()
            .find(|other| self.lease_usable(other).is_ok());
        let branch = php_branch(name.as_str());

        installed.map(|other| other.to_string()).or_else(|| {
            [php_branch(PHP_VERSION)]
                .into_iter()
                .chain(
                    PHP_SECURITY_FLOOR
                        .iter()
                        .rev()
                        .map(|(branch, _)| (*branch).to_owned()),
                )
                .find(|other| *other != branch)
        })
    }

    fn project_error(&self, file: &Path, error: io::Error) -> Box<dyn Error> {
        self.error(
            CliProblemCode::ConfigInvalid,
            Some(crate::problem::ProblemPhase::Config),
            format!("Cannot read {}: {error}", file.display()),
        )
    }

    fn show_build(&self) -> Result<(), Box<dyn Error>> {
        let default = self.read_default()?;
        let selected = crate::handoff::select_php(self.config.as_ref().expect("project session"))
            .map_err(|error| self.problem(None, *error))?;
        let (lease, file, source) = match &selected {
            PhpSelection::ExplicitBuiltin => (None, None, SelectionSource::Environment),
            PhpSelection::FallbackBuiltin => (None, None, SelectionSource::Builtin),
            PhpSelection::Environment(lease) => (Some(lease), None, SelectionSource::Environment),
            PhpSelection::Project { file, build } => {
                (Some(build), Some(file.as_path()), SelectionSource::Project)
            }
            PhpSelection::GlobalDefault(lease) => (Some(lease), None, SelectionSource::Global),
        };
        let profile = lease.map(|lease| self.read_profile(lease)).transpose()?;
        let version = profile
            .as_ref()
            .map_or(ripht::execution::PHP_VERSION, RuntimeProfile::php_version);
        self.render_selection(version, lease, file, source, default.as_ref(), false)
    }

    fn read_default(&self) -> Result<Option<BuildSelection>, Box<dyn Error>> {
        self.store
            .default_build()
            .map_err(|error| self.fail(&error))
    }

    fn read_profile(&self, lease: &BuildLease) -> Result<RuntimeProfile, Box<dyn Error>> {
        const LIMIT: u64 = 1024 * 1024;
        let mut contents = String::new();
        File::open(lease.path().join("ripht-runtime.json"))
            .and_then(|file| file.take(LIMIT + 1).read_to_string(&mut contents))
            .map_err(|error| {
                self.problem(
                    None,
                    Problem::io(
                        CliProblemCode::BuildLoadFailed,
                        "Ripht could not read the PHP build information.",
                        &error,
                    ),
                )
            })?;
        if contents.len() as u64 > LIMIT {
            return Err(self.error(
                CliProblemCode::BuildLoadFailed,
                None,
                "The PHP build report is too large.".to_owned(),
            ));
        }
        RuntimeProfile::from_json(&contents).map_err(|error| {
            self.problem(
                None,
                Problem::reported(
                    CliProblemCode::BuildLoadFailed,
                    "The PHP build information is invalid.",
                )
                .debug(error),
            )
        })
    }

    fn render_selection(
        &self,
        version: &str,
        lease: Option<&BuildLease>,
        file: Option<&Path>,
        source: SelectionSource,
        default: Option<&BuildSelection>,
        selected_now: bool,
    ) -> Result<(), Box<dyn Error>> {
        let default = default.map(|selection| selection.name.as_str());
        let from = match source {
            SelectionSource::Environment => "RIPHT_PHP_BUILD".to_owned(),
            SelectionSource::Project => file
                .expect("a project pin has a file")
                .display()
                .to_string(),
            SelectionSource::Global => "your default".to_owned(),
            SelectionSource::Builtin => "this Ripht executable".to_owned(),
        };
        let mut text = format!(
            "PHP {version} (from {from})\nDefault: {}",
            default.unwrap_or("not set")
        );
        let missed = self
            .config
            .as_ref()
            .filter(|_| selected_now)
            .and_then(|config| Some((store_from_option(config)?, store_without_option(config)?)));
        if let Some((store, elsewhere)) = &missed {
            let store = store.display().to_string();
            text.push_str(&format!(
                "\nCommands without --build-store look in '{}'. Repeat `{}`, or set `{}`, which `ripht run` needs.",
                elsewhere.display(),
                shell_text(&["--build-store".to_owned(), store.clone()]),
                shell_text(&[format!("RIPHT_BUILD_STORE={store}")]),
            ));
        }
        self.render(
            &UseReport {
                version,
                source,
                build_id: lease.map(|lease| lease.build_id().as_str()),
                file,
                default,
                build_store: missed.as_ref().map(|(store, _)| *store),
            },
            &text,
            None,
        )
    }
}

/// Whether the project's `pin` selects the build `name`.
pub(super) fn is_pinned(names: &BTreeMap<BuildName, BuildId>, pin: &str, name: &BuildName) -> bool {
    if let Ok(id) = BuildId::parse(pin) {
        return names.get(name) == Some(&id);
    }
    BuildName::parse(pin)
        .ok()
        .and_then(|pin| resolve_build_name(names, &pin))
        .map_or(pin == name.as_str(), |(selected, _)| selected == name)
}

fn probe_worker(lease: &BuildLease, version: &str) -> Result<(), Box<Problem>> {
    let command = Command::new(lease.worker())
        .args(["run", "-n", "-r", "echo PHP_VERSION;"])
        .env("RIPHT_PHP_BUILD", "builtin")
        .timeout(crate::FIRST_START_TIMEOUT)
        .timeout_grace(Duration::from_secs(1))
        .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(4096));
    let code = CliProblemCode::PhpProbeFailed;
    let message = format!("Ripht could not start PHP {version}.");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Box::new(Problem::io(code, message.clone(), &error)))?;
    let output = runtime
        .block_on(JobRunner::new().output_bytes(&command))
        .map_err(|error| Box::new(Problem::reported(code, message.clone()).debug(error)))?;
    if output.outcome() == Outcome::Exited(0)
        && !output.truncated()
        && output.stdout() == version.as_bytes()
    {
        return Ok(());
    }
    let stderr = output.stderr();
    let mut problem = Problem::reported(code, message).debug(format!("{:?}", output.outcome()));
    if !stderr.is_empty() {
        problem = problem.external(Source::Php, stderr);
    }
    Err(Box::new(problem))
}
