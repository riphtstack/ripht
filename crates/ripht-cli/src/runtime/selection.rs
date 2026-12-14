use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use processkit::{Command, JobRunner, Outcome, OutputBufferPolicy, ProcessRunner};
use ripht::PhpBuild;
use ripht::advanced::build::{BuildLease, PhpRelease};
use ripht::build::{BuildId, BuildName, BuildSelection};
use ripht::config::PhpSelection;
use ripht::runtime::RuntimeProfileMetadata;
use serde::Serialize;
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Table, value};

use super::{InstalledBuild, Session, StoreError};
use crate::host_commands::{bundle_problem, uses_global_runtime_store};
use crate::problem::{Problem, Source};

mod cargo_project;

#[derive(Serialize)]
struct SelectedPhp<'a> {
    version: &'a str,
    source: &'static str,
    generation: Option<&'a str>,
    file: Option<&'a Path>,
    default: Option<&'a str>,
}

impl Session {
    pub(super) fn check_project_selection(&self) -> Result<(), Box<dyn Error>> {
        if let Some(file) = self.config.as_ref().and_then(project_file) {
            cargo_project::workspace(&file).map_err(|error| {
                self.problem(
                    Some("config"),
                    Problem::reported(
                        "config_write_failed",
                        format!("Ripht couldn't connect Cargo to '{}'.", file.display()),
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
        let lease = match self.store.acquire_named(&name) {
            Ok(lease) if let Some(older) = super::made_by_older_ripht(lease.path()) => {
                drop(lease);
                if !self.install_requested_php(requested)? {
                    let extra: &[&str] = if global { &["--global"] } else { &[] };
                    let problem = Problem::other_ripht_build(&older, extra)
                        .expect("an older build's schema error");
                    return Err(self.problem(None, problem));
                }
                self.store
                    .acquire_named(&name)
                    .map_err(|error| self.fail(&error))?
            }
            Ok(lease) => lease,
            Err(StoreError::BuildNotFound { .. }) if self.install_requested_php(requested)? => self
                .store
                .acquire_named(&name)
                .map_err(|error| self.fail(&error))?,
            Err(error) => return Err(self.fail(&error)),
        };
        self.select_build(&name, &lease, global)
    }

    pub(super) fn select_installed_build(
        &self,
        name: &BuildName,
        expected: &BuildId,
    ) -> Result<(), Box<dyn Error>> {
        let lease = self
            .store
            .acquire_named(name)
            .map_err(|error| self.fail(&error))?;
        if lease.build_id() != expected {
            return Err(self.fail(&StoreError::BuildChanged { name: name.clone() }));
        }
        self.select_build(name, &lease, false)
    }

    fn select_build(
        &self,
        name: &BuildName,
        lease: &BuildLease,
        global: bool,
    ) -> Result<(), Box<dyn Error>> {
        let bundle = PhpBuild::open(lease.path()).map_err(|error| {
            self.problem(
                None,
                bundle_problem(&error).with_code("runtime_load_failed"),
            )
        })?;
        let version = bundle.metadata().php_version();
        probe_worker(lease, version).map_err(|error| self.problem(Some("probe"), *error))?;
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
            cargo_project::reference(file).map_err(|error| {
                self.problem(
                    Some("config"),
                    Problem::reported(
                        "config_write_failed",
                        format!("Ripht couldn't connect Cargo to '{}'.", file.display()),
                    )
                    .debug(error),
                )
            })?;
            set_project_build(file, pin).map_err(|error| {
                self.problem(
                    Some("config"),
                    Problem::io(
                        "config_write_failed",
                        format!("Ripht couldn't save '{}'.", file.display()),
                        &error,
                    ),
                )
            })?;
            default
        } else {
            Some(
                self.store
                    .select_named(name, lease.build_id())
                    .map_err(|error| self.fail(&error))?,
            )
        };

        self.render_selection(
            version,
            Some(lease),
            project.as_deref(),
            if project.is_some() {
                "project"
            } else {
                "global"
            },
            default.as_ref(),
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
                && self.project_pins(pin, &name)? {
                return Err(self.error("build_in_use", None, format!("PHP build {name} is pinned in {}. Select another build here with `ripht use <name>`.", file.display())));
            }
            Ok(directory)
        }).transpose()?;
        let id = self.store.remove_name(&name).map_err(|error| match error {
            StoreError::BuildIsDefault { .. } => {
                let mut command = Vec::new();
                if self.config.as_ref().is_some_and(|config| !uses_global_runtime_store(config)) {
                    command.extend([
                        "env".to_owned(),
                        format!("RIPHT_RUNTIME_STORE={}", self.store.root().display()),
                    ]);
                }
                command.extend(["ripht", "use", "<name>", "--global"].map(str::to_owned));
                self.problem(
                    None,
                    Problem::reported(
                        error.code(),
                        format!("PHP build {name} is the default in this store. Select another build before removing it."),
                    ).next(command),
                )
            }
            _ => self.fail(&error),
        })?;
        drop(project);
        self.render(
            &InstalledBuild {
                name: name.as_str(),
                generation: id.as_str(),
            },
            &format!("Removed {name}."),
            None,
        )
    }

    fn project_error(&self, file: &Path, error: io::Error) -> Box<dyn Error> {
        self.error(
            "config_invalid",
            Some("config"),
            format!("Cannot read {}: {error}", file.display()),
        )
    }

    fn project_pins(&self, pin: &str, name: &BuildName) -> Result<bool, Box<dyn Error>> {
        if pin == name.as_str() {
            return Ok(true);
        }
        let names = self
            .store
            .named_builds()
            .map_err(|error| self.fail(&error))?;
        let Some(id) = names.get(name) else {
            return Ok(false);
        };
        if pin == id.as_str() {
            return Ok(true);
        }
        let Some(release) = PhpRelease::parse(name.as_str()) else {
            return Ok(false);
        };
        if release.branch() != pin {
            return Ok(false);
        }
        let branch = self.parse_name(pin)?;
        let selected = self
            .store
            .lease_named_worker(&branch)
            .map_err(|error| self.fail(&error))?;
        Ok(selected.build_id() == id)
    }

    fn show_build(&self) -> Result<(), Box<dyn Error>> {
        let default = self.read_default()?;
        let selected = crate::handoff::select_php(self.config.as_ref().expect("project session"))
            .map_err(|error| self.problem(None, *error))?;
        let (lease, file, source) = match &selected {
            PhpSelection::Builtin { explicit } => (
                None,
                None,
                if *explicit { "environment" } else { "builtin" },
            ),
            PhpSelection::Environment(lease) => (Some(lease), None, "environment"),
            PhpSelection::Project { file, build } => (Some(build), Some(file.as_path()), "project"),
            PhpSelection::GlobalDefault(lease) => (Some(lease), None, "global"),
        };
        let profile = lease.map(|lease| self.read_profile(lease)).transpose()?;
        let version = profile.as_ref().map_or(
            ripht::execution::PHP_VERSION,
            RuntimeProfileMetadata::php_version,
        );
        self.render_selection(version, lease, file, source, default.as_ref())
    }

    fn read_default(&self) -> Result<Option<BuildSelection>, Box<dyn Error>> {
        self.store
            .default_build()
            .map_err(|error| self.fail(&error))
    }

    fn read_profile(&self, lease: &BuildLease) -> Result<RuntimeProfileMetadata, Box<dyn Error>> {
        const LIMIT: u64 = 1024 * 1024;
        let mut contents = String::new();
        File::open(lease.path().join("ripht-runtime.json"))
            .and_then(|file| file.take(LIMIT + 1).read_to_string(&mut contents))
            .map_err(|error| {
                self.problem(
                    None,
                    Problem::io(
                        "runtime_load_failed",
                        "Ripht couldn't read the PHP build information.",
                        &error,
                    ),
                )
            })?;
        if contents.len() as u64 > LIMIT {
            return Err(self.error(
                "runtime_load_failed",
                None,
                "The PHP build report is too large.".to_owned(),
            ));
        }
        RuntimeProfileMetadata::from_json(&contents).map_err(|error| {
            self.problem(
                None,
                Problem::reported(
                    "runtime_load_failed",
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
        source: &'static str,
        default: Option<&BuildSelection>,
    ) -> Result<(), Box<dyn Error>> {
        let default = default.map(|selection| selection.name.as_str());
        let from = match source {
            "environment" => "RIPHT_PHP_BUILD".to_owned(),
            "project" => file
                .expect("a project pin has a file")
                .display()
                .to_string(),
            "global" => "your default".to_owned(),
            _ => "this Ripht executable".to_owned(),
        };
        let text = format!(
            "PHP {version} (from {from})\nDefault: {}",
            default.unwrap_or("not set")
        );
        self.render(
            &SelectedPhp {
                version,
                source,
                generation: lease.map(|lease| lease.build_id().as_str()),
                file,
                default,
            },
            &text,
            None,
        )
    }
}

fn project_file(config: &ripht::RiphtConfig) -> Option<PathBuf> {
    if let Some(path) = config.config_file() {
        return Some(path.to_path_buf());
    }
    let root = config.app_root();
    let home = std::env::home_dir().and_then(|home| home.canonicalize().ok());
    let boundary = home
        .as_deref()
        .filter(|home| root.starts_with(home))
        .unwrap_or(root);
    for directory in root.ancestors() {
        if directory.join("composer.json").is_file() || directory.join("Cargo.toml").is_file() {
            return Some(directory.join("ripht.toml"));
        }
        if directory == boundary {
            break;
        }
    }
    None
}

fn project_target(file: &Path) -> io::Result<PathBuf> {
    match file.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !file.is_symlink() => {
            Ok(file.to_path_buf())
        }
        Err(error) => Err(error),
    }
}

fn lock_project(path: &Path, write: bool) -> io::Result<File> {
    let directory = File::open(
        path.parent()
            .ok_or_else(|| io::Error::other("the file has no parent directory"))?,
    )?;
    if write {
        directory.lock()?;
    } else {
        directory.lock_shared()?;
    }
    Ok(directory)
}

fn project_document(path: &Path) -> io::Result<(DocumentMut, Option<fs::Permissions>)> {
    match File::open(path) {
        Ok(mut file) => {
            let permissions = file.metadata()?.permissions();
            let mut contents = String::new();
            file.read_to_string(&mut contents)?;
            let config = contents.parse::<DocumentMut>().map_err(io::Error::other)?;
            Ok((config, Some(permissions)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((DocumentMut::new(), None)),
        Err(error) => Err(error),
    }
}

fn set_project_build(file: &Path, name: &str) -> io::Result<()> {
    let target = project_target(file)?;
    let directory = lock_project(&target, true)?;
    let (mut config, permissions) = project_document(&target)?;
    let php = config
        .entry("php")
        .or_insert_with(|| Item::Table(Table::new()));
    let php = php
        .as_table_like_mut()
        .ok_or_else(|| io::Error::other("[php] must be a table"))?;
    if php.get("build").and_then(Item::as_str) == Some(name) {
        return Ok(());
    }
    php.insert("build", value(name));
    write_project_document(&target, &config, permissions, &directory)
}

fn write_project_document(
    target: &Path,
    config: &DocumentMut,
    permissions: Option<fs::Permissions>,
    directory: &File,
) -> io::Result<()> {
    let parent = target
        .parent()
        .expect("a locked configuration has a parent directory");
    let mut stage = NamedTempFile::new_in(parent)?;
    if let Some(permissions) = permissions {
        stage.as_file().set_permissions(permissions)?;
    }
    write!(stage, "{config}")?;
    stage.as_file().sync_all()?;
    stage.persist(target)?;
    directory.sync_all()?;
    Ok(())
}

fn probe_worker(lease: &BuildLease, version: &str) -> Result<(), Box<Problem>> {
    let command = Command::new(lease.worker())
        .args(["run", "-n", "-r", "echo PHP_VERSION;"])
        .env("RIPHT_PHP_BUILD", "builtin")
        .timeout(Duration::from_secs(5))
        .timeout_grace(Duration::from_secs(1))
        .output_buffer(OutputBufferPolicy::unbounded().with_max_bytes(4096));
    let code = "php_probe_failed";
    let message = format!("Ripht couldn't start PHP {version}.");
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
