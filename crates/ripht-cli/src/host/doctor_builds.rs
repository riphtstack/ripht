//! Build-agreement checks for `ripht doctor` and `ripht doctor --cargo`.
//!
//! Compares the PHP build used by `ripht run`, `ripht serve`, and Cargo
//! (`.cargo/config.toml`, `RIPHT_PHP_SAPI_PREFIX`, `RIPHT_PHP_BUILD`,
//! `RIPHT_PHP_PROJECT`, or the default store) so mismatches between CLI,
//! server, and Rust native builds surface before serving or compiling.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ripht::Config;
use ripht::PhpBuild;
use ripht::advanced::execution::php_path;
use ripht::config::PhpSelection;
use ripht_runtime_manifest::cargo_selection::{
    BUILD_ENV, CargoPhpSource, CargoPrefixOrigin, HOME_ENV, PROJECT_ENV, STORE_ENV,
    managed_php_prefix, prefix_diagnostic, selection_diagnostic,
};
use ripht_runtime_manifest::{
    BuildId, PHP_PREFIX_ENV, PHP_VERSION_ENV, php_version, prefix_candidates, query_libs,
    select_php_prefix,
};
use serde::Serialize;
use toml_edit::DocumentMut;

use crate::handoff::{self, LeasedBuild};
use crate::locations::store_without_option;
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase, toml_reason};
use crate::unusable_build::store_from_option;
use crate::{JsonAlreadyRendered, emit_json_response, write_stdout};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BuildAgreement {
    Match,
    VersionMatch,
    CargoNotConfigured,
    Different,
    Unavailable,
}

#[derive(Debug, Serialize)]
pub(super) struct DoctorBuilds {
    run: BuildChoice,
    serve: BuildChoice,
    cargo: BuildChoice,
    agreement: BuildAgreement,
}

#[derive(Debug, Serialize)]
struct BuildChoice {
    php_version: Option<String>,
    build_id: Option<String>,
    source: String,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<PathBuf>,
    #[serde(skip)]
    inconclusive: bool,
}

impl BuildChoice {
    fn selected(version: &str, id: Option<&BuildId>, source: impl Into<String>) -> Self {
        Self {
            php_version: Some(version.to_owned()),
            build_id: id.map(|id| id.as_str().to_owned()),
            source: source.into(),
            error: None,
            prefix: None,
            inconclusive: false,
        }
    }

    fn unavailable(source: &str, error: Option<String>) -> Self {
        Self {
            php_version: None,
            build_id: None,
            source: source.to_owned(),
            error,
            prefix: None,
            inconclusive: false,
        }
    }

    fn report(&self) -> String {
        if let Some(version) = &self.php_version {
            match self.prefix.as_deref() {
                Some(prefix) => {
                    format!("PHP {version} at '{}' ({})", prefix.display(), self.source)
                }
                None => format!("PHP {version} ({})", self.source),
            }
        } else if let Some(error) = &self.error {
            format!("{} ({error})", self.source)
        } else {
            self.source.clone()
        }
    }
}

impl DoctorBuilds {
    pub(super) fn inspect(config: &Config, bundle: &PhpBuild, build: Option<&LeasedBuild>) -> Self {
        // `ripht run` and Cargo have no --build-store, only the variable.
        let named_store = store_without_option(config).and_then(|_| store_from_option(config));
        let mut run = run_choice(config);
        if let Some(store) = named_store.filter(|_| run.build_id.is_some()) {
            run.source.push_str(&store_note(store));
        }
        let serve_id = build
            .map(LeasedBuild::build_id)
            .cloned()
            .or_else(|| BuildId::parse(bundle.root().file_name()?.to_str()?).ok());
        let serve_source = build
            .and_then(|build| selection_source(config, build.build_id()))
            .unwrap_or_else(|| {
                if build.is_some() {
                    "from the running PHP executable".to_owned()
                } else {
                    "from the app's installed PHP build".to_owned()
                }
            });
        let serve = BuildChoice {
            prefix: cfg!(windows).then(|| dunce::simplified(bundle.root()).to_path_buf()),
            ..BuildChoice::selected(
                bundle.metadata().php_version(),
                serve_id.as_ref(),
                serve_source,
            )
        };
        let cargo = cargo_choice(config.app_root(), None, Some(bundle), named_store);
        // Windows serves from its own store, apart from the prefixes Cargo links,
        // so the two never share a generation.
        let cargo_differs = if cfg!(windows) {
            differs_in_version(&cargo, &serve)
        } else {
            differs(&cargo, &serve)
        };
        let agreement = if differs(&run, &serve) || cargo_differs {
            BuildAgreement::Different
        } else if run.error.is_some() || cargo.error.is_some() {
            BuildAgreement::Unavailable
        } else if cargo.php_version.is_none() {
            BuildAgreement::CargoNotConfigured
        } else if run.build_id.is_some() && serve.build_id.is_some() && cargo.build_id.is_some() {
            BuildAgreement::Match
        } else {
            BuildAgreement::VersionMatch
        };
        Self {
            run,
            serve,
            cargo,
            agreement,
        }
    }

    /// Why `ripht run`, `ripht serve` and Cargo do not use the same PHP, if they
    /// do not.
    pub(super) fn mismatch(&self) -> Option<String> {
        match self.agreement {
            BuildAgreement::Match
            | BuildAgreement::VersionMatch
            | BuildAgreement::CargoNotConfigured => None,
            BuildAgreement::Different => Some(
                "`ripht run`, `ripht serve`, and Cargo do not use the same PHP build.".to_owned(),
            ),
            BuildAgreement::Unavailable => {
                let [run, cargo] = [("`ripht run`", &self.run), ("Cargo", &self.cargo)]
                    .map(|(user, choice)| Some((user, choice.error.as_deref()?)));
                run.or(cargo).map(|(user, error)| {
                    format!("Ripht cannot tell which PHP build {user} uses. {error}")
                })
            }
        }
    }

    pub(super) fn text(&self) -> String {
        format!(
            "ripht run: {}\nripht serve: {}\nCargo: {}",
            self.run.report(),
            self.serve.report(),
            self.cargo.report(),
        )
    }
}

/// What `ripht run` and Cargo need to find a build in `store`.
fn store_note(store: &Path) -> String {
    format!(", with {STORE_ENV}={}", php_path(store).display())
}

fn differs(left: &BuildChoice, right: &BuildChoice) -> bool {
    differs_in_version(left, right)
        || left
            .build_id
            .as_ref()
            .zip(right.build_id.as_ref())
            .is_some_and(|(left, right)| left != right)
}

fn differs_in_version(left: &BuildChoice, right: &BuildChoice) -> bool {
    left.php_version
        .as_ref()
        .zip(right.php_version.as_ref())
        .is_some_and(|(left, right)| left != right)
}

/// Reports the PHP build used by `ripht run` on Windows (always the PHP built
/// into `ripht.exe`).
#[cfg(windows)]
fn run_choice(_config: &Config) -> BuildChoice {
    BuildChoice::selected(ripht::execution::PHP_VERSION, None, "built into Ripht")
}

#[cfg(unix)]
fn run_choice(config: &Config) -> BuildChoice {
    match handoff::select_php(config) {
        Ok(PhpSelection::ExplicitBuiltin) => {
            BuildChoice::selected(ripht::execution::PHP_VERSION, None, "from RIPHT_PHP_BUILD")
        }
        Ok(PhpSelection::FallbackBuiltin) => {
            BuildChoice::selected(ripht::execution::PHP_VERSION, None, "built into Ripht")
        }
        Ok(selection) => {
            let Some((lease, source)) = described(&selection) else {
                unreachable!("installed PHP selection")
            };
            match php_version(&lease.path().join("prefix")) {
                Some(version) => BuildChoice::selected(&version, Some(lease.build_id()), source),
                None => BuildChoice::unavailable(
                    "unavailable",
                    Some("The selected PHP build has no readable version.".into()),
                ),
            }
        }
        Err(error) => BuildChoice::unavailable("unavailable", Some(error.to_string())),
    }
}

fn selection_source(config: &Config, id: &BuildId) -> Option<String> {
    let selection = handoff::select_php(config).ok()?;
    let (lease, source) = described(&selection)?;
    (lease.build_id() == id).then_some(source)
}

fn described(
    selection: &PhpSelection<ripht::advanced::build::BuildLease>,
) -> Option<(&ripht::advanced::build::BuildLease, String)> {
    match selection {
        PhpSelection::Environment(lease) => Some((lease, "from RIPHT_PHP_BUILD".into())),
        PhpSelection::Project { file, build } => {
            Some((build, format!("from {}", php_path(file).display())))
        }
        PhpSelection::GlobalDefault(lease) => Some((lease, "from your default".into())),
        PhpSelection::ExplicitBuiltin | PhpSelection::FallbackBuiltin => None,
    }
}

#[derive(Serialize)]
struct CargoReport<'a> {
    invocation_dir: &'a Path,
    target: &'a str,
    cargo: BuildChoice,
}

pub(super) fn cargo_doctor(
    manifest_path: Option<&Path>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = std::env::current_dir().map_err(|error| {
        crate::render_problem(
            json,
            CommandName::Doctor,
            Some(ProblemPhase::Cargo),
            Problem::io(
                CliProblemCode::CargoCheckUnavailable,
                "Ripht could not read the working directory.",
                &error,
            ),
        )
    })?;
    let cargo = cargo_choice(&directory, manifest_path, None, None);
    let target = host_target();
    let problem = cargo.php_version.is_none().then(|| {
        if cargo.inconclusive {
            let mut command = vec!["cargo".to_owned(), "check".to_owned()];
            if let Some(path) = manifest_path {
                command.extend([
                    "--manifest-path".to_owned(),
                    path.to_string_lossy().into_owned(),
                ]);
            }
            Problem::reported(CliProblemCode::CargoCheckInconclusive, cargo.report()).next(command)
        } else {
            Problem::reported(CliProblemCode::CargoPhpUnavailable, cargo.report())
        }
    });
    if json {
        emit_json_response(
            CommandName::Doctor,
            problem.is_none(),
            Some(CargoReport {
                invocation_dir: &directory,
                target: &target,
                cargo,
            }),
            problem.as_ref().map(Problem::json),
        )?;
        if problem.is_some() {
            return Err(Box::new(JsonAlreadyRendered));
        }
    } else if let Some(problem) = problem {
        return Err(Box::new(problem));
    } else {
        write_stdout(|stdout| writeln!(stdout, "Cargo ({target}): {}", cargo.report()))?;
    }
    Ok(())
}

fn cargo_choice(
    directory: &Path,
    manifest_path: Option<&Path>,
    bundle: Option<&PhpBuild>,
    named_store: Option<&Path>,
) -> BuildChoice {
    let manifest = match manifest_path {
        Some(path) => Some(directory.join(path)),
        None => directory
            .ancestors()
            .map(|path| path.join("Cargo.toml"))
            .find(|path| path.is_file()),
    };
    if let Some(path) = manifest {
        if let Err(error) = fs::File::open(&path).and_then(|file| {
            if file.metadata()?.is_file() {
                Ok(())
            } else {
                Err(io::Error::other("expected a Cargo manifest file"))
            }
        }) {
            return BuildChoice::unavailable(
                "Cargo manifest unavailable",
                Some(format!("{}: {error}", path.display())),
            );
        }
    } else {
        return BuildChoice::unavailable("no Cargo project here", None);
    }
    let settings = match cargo_settings(directory) {
        Ok(settings) => settings,
        Err(error) => return inconclusive(&error),
    };
    match configured_cargo_choice(directory, bundle, &settings, named_store) {
        Ok(choice) => choice,
        Err(error) => BuildChoice::unavailable("Cargo PHP unavailable", Some(error.to_string())),
    }
}

fn inconclusive(error: &io::Error) -> BuildChoice {
    let mut choice = BuildChoice::unavailable("Cargo check inconclusive", Some(error.to_string()));
    choice.inconclusive = true;
    choice
}

/// The last part of the target `ripht` was built for, empty on macOS.
const TARGET_ENV: &str = if cfg!(target_env = "gnu") {
    "gnu"
} else if cfg!(target_env = "musl") {
    "musl"
} else if cfg!(target_env = "msvc") {
    "msvc"
} else {
    ""
};

fn host_target() -> String {
    let arch = std::env::consts::ARCH;
    if cfg!(target_os = "macos") {
        format!("{arch}-apple-darwin")
    } else if cfg!(windows) {
        format!("{arch}-pc-windows-{TARGET_ENV}")
    } else {
        format!("{arch}-unknown-linux-{TARGET_ENV}")
    }
}

fn configured_cargo_choice(
    project: &Path,
    bundle: Option<&PhpBuild>,
    settings: &CargoSettings,
    named_store: Option<&Path>,
) -> Result<BuildChoice, Box<dyn std::error::Error>> {
    let named_store = named_store.filter(|_| !settings.contains_key(STORE_ENV));
    let env = |key: &str| match (settings.get(key), named_store) {
        (Some((value, _)), _) => Some(value.clone()),
        (None, Some(store)) if key == STORE_ENV => Some(store.into()),
        _ => std::env::var_os(key),
    };
    let source = |key: &str| match settings.get(key) {
        Some((_, Some(file))) => format!(
            "from {}",
            file.strip_prefix(project).unwrap_or(file).display()
        ),
        _ => format!("from {key}"),
    };
    let home = std::env::home_dir();
    let explicit = env(PHP_PREFIX_ENV).map(PathBuf::from);
    let mut generation = None;
    let (selected, origin, prefix_origin) = if explicit.is_some() {
        (
            explicit,
            source(PHP_PREFIX_ENV),
            CargoPrefixOrigin::Explicit,
        )
    } else {
        match managed_php_prefix(home.as_deref(), env, |_| {})
            .map_err(|error| io::Error::other(selection_diagnostic(&error, std::env::consts::OS)))?
        {
            Some(selected) => {
                generation = Some(selected.build_id);
                let prefix_origin = match selected.source {
                    CargoPhpSource::Environment => CargoPrefixOrigin::Environment,
                    CargoPhpSource::Project(_) | CargoPhpSource::Default => {
                        CargoPrefixOrigin::Managed
                    }
                };
                let mut origin = match selected.source {
                    CargoPhpSource::Environment => source(BUILD_ENV),
                    CargoPhpSource::Project(path) => {
                        if settings
                            .get(PROJECT_ENV)
                            .is_some_and(|(_, file)| file.is_some())
                        {
                            source(PROJECT_ENV)
                        } else {
                            format!("from {} via {PROJECT_ENV}", path.display())
                        }
                    }
                    CargoPhpSource::Default => "from your default".into(),
                };
                origin.push_str(&named_store.map(store_note).unwrap_or_default());
                (Some(selected.prefix), origin, prefix_origin)
            }
            None => (
                None,
                if env(PHP_VERSION_ENV).is_some() {
                    source(PHP_VERSION_ENV)
                } else {
                    "from the system PHP search".into()
                },
                CargoPrefixOrigin::Fallback,
            ),
        }
    };
    if selected.as_deref().is_some_and(Path::is_relative) {
        return Ok(inconclusive(&io::Error::other(format!(
            "Set {PHP_PREFIX_ENV} to an absolute path or use Cargo's relative = true setting so Ripht can resolve it."
        ))));
    }
    let version = env(PHP_VERSION_ENV);
    let version = version.as_deref().map(std::ffi::OsStr::to_string_lossy);
    let candidates = prefix_candidates(
        home.as_deref().and_then(Path::to_str),
        version.as_deref(),
        selected.as_deref(),
    )?;
    let prefix = select_php_prefix(
        std::env::consts::OS,
        std::env::consts::ARCH,
        TARGET_ENV,
        &candidates,
        query_libs,
    )
    .map_err(|error| {
        io::Error::other(format!(
            "{origin}\n{}",
            prefix_diagnostic(
                &error,
                prefix_origin,
                std::env::consts::OS,
                version.as_deref()
            )
        ))
    })?;
    let version = php_version(prefix.path())
        .ok_or_else(|| io::Error::other("Cargo's PHP build has no readable version"))?;
    if generation.is_none()
        && let Some(bundle) = bundle
        && let Ok(path) = prefix.path().canonicalize()
        && bundle
            .root()
            .join("prefix")
            .canonicalize()
            .is_ok_and(|bundle_prefix| path == bundle_prefix)
    {
        generation = bundle
            .root()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|id| BuildId::parse(id).ok());
    }
    let mut choice = BuildChoice::selected(&version, generation.as_ref(), origin);
    choice.prefix = Some(prefix.path().to_path_buf());
    Ok(choice)
}

type CargoSettings = BTreeMap<&'static str, (OsString, Option<PathBuf>)>;

#[derive(Default)]
struct CargoEnvSetting {
    value: Option<(String, PathBuf)>,
    force: Option<bool>,
    relative: Option<bool>,
    table: Option<bool>,
}

fn cargo_settings(project: &Path) -> io::Result<CargoSettings> {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(|path| project.join(path))
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
    let directories = project
        .ancestors()
        .map(|path| path.join(".cargo"))
        .chain(cargo_home);
    let mut settings = BTreeMap::<&str, CargoEnvSetting>::new();
    let mut target = None;
    for directory in directories {
        let legacy = directory.join("config");
        let file = if legacy.try_exists()? {
            legacy
        } else {
            directory.join("config.toml")
        };
        let contents = match fs::read_to_string(&file) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let content = contents.parse::<DocumentMut>().map_err(|error| {
            io::Error::other(format!("{}: {}", file.display(), toml_reason(&error)))
        })?;
        if content.contains_key("include") {
            return Err(io::Error::other(format!(
                "{} includes other Cargo configuration files. Run `cargo check` to check that configuration.",
                file.display()
            )));
        }
        if let Some(value) = content.get("build").and_then(|build| build.get("target")) {
            let value = value.as_str().ok_or_else(|| io::Error::other("Cargo's build.target uses a target list. Run `cargo check` with the intended target."))?;
            target.get_or_insert_with(|| value.to_owned());
        }
        let Some(env) = content.get("env") else {
            continue;
        };
        let env = env.as_table_like().ok_or_else(|| {
            io::Error::other(format!(
                "Cargo's env setting must be a table in {}.",
                file.display()
            ))
        })?;
        for key in [
            PHP_PREFIX_ENV,
            BUILD_ENV,
            PROJECT_ENV,
            PHP_VERSION_ENV,
            STORE_ENV,
            HOME_ENV,
        ] {
            let Some(item) = env.get(key) else { continue };
            let setting = settings.entry(key).or_default();
            let is_table = item.as_table_like().is_some();
            let invalid = || {
                io::Error::other(format!(
                    "Cargo setting {key} has an unsupported format in {}.",
                    file.display()
                ))
            };
            if setting.table.is_some_and(|table| table != is_table) {
                return Err(invalid());
            }
            setting.table = Some(is_table);
            if let Some(table) = item.as_table_like() {
                if let Some(value) = table.get("value") {
                    let value = value.as_str().ok_or_else(invalid)?;
                    setting
                        .value
                        .get_or_insert_with(|| (value.to_owned(), file.clone()));
                }
                if let Some(force) = table.get("force") {
                    setting
                        .force
                        .get_or_insert(force.as_bool().ok_or_else(invalid)?);
                }
                if let Some(relative) = table.get("relative") {
                    setting
                        .relative
                        .get_or_insert(relative.as_bool().ok_or_else(invalid)?);
                }
            } else {
                let value = item.as_str().ok_or_else(invalid)?;
                setting
                    .value
                    .get_or_insert_with(|| (value.to_owned(), file.clone()));
            }
        }
    }
    let target = std::env::var("CARGO_BUILD_TARGET").ok().or(target);
    if let Some(target) = target
        && target != host_target()
    {
        return Err(io::Error::other(format!(
            "Cargo is configured for {target}. Run `cargo check` to check that target."
        )));
    }
    settings
        .into_iter()
        .map(|(key, setting)| {
            let (value, file) = setting
                .value
                .ok_or_else(|| io::Error::other(format!("Cargo setting {key} needs a value.")))?;
            let effective = if let Some(value) =
                std::env::var_os(key).filter(|_| setting.force != Some(true))
            {
                (value, None)
            } else if setting.relative == Some(true) {
                let value = file
                    .parent()
                    .and_then(Path::parent)
                    .unwrap_or(project)
                    .join(value);
                (value.into_os_string(), Some(file))
            } else {
                (value.into(), Some(file))
            };
            Ok((key, effective))
        })
        .collect()
}
