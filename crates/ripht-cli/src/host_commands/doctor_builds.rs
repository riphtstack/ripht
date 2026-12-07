use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ripht::advanced::runtime::RuntimeBundle;
use ripht::config::{ConfigOverrides, PhpSelection, RiphtConfig};
use ripht_runtime_manifest::cargo_selection::{
    BUILD_ENV, CargoPhpSource, HOME_ENV, PROJECT_ENV, STORE_ENV, managed_php_prefix,
};
use ripht_runtime_manifest::{
    PHP_PREFIX_ENV, PHP_VERSION_ENV, RuntimeGenerationId, php_version, prefix_candidates,
    query_libs, select_php_prefix,
};
use serde::Serialize;
use toml_edit::{DocumentMut, Item};

use super::{resolve_php_config, settings_problem};
use crate::handoff::{self, Worker};
use crate::problem::enabled;

#[derive(Debug, Serialize)]
pub(super) struct DoctorBuilds {
    run: BuildChoice,
    serve: BuildChoice,
    cargo: BuildChoice,
    agreement: &'static str,
}

#[derive(Debug, Serialize)]
struct BuildChoice {
    php_version: Option<String>,
    generation: Option<String>,
    source: String,
    error: Option<String>,
}

impl BuildChoice {
    fn selected(
        version: &str,
        id: Option<&RuntimeGenerationId>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            php_version: Some(version.to_owned()),
            generation: id.map(|id| id.as_str().to_owned()),
            source: source.into(),
            error: None,
        }
    }

    fn unavailable(source: &str, error: Option<String>) -> Self {
        Self {
            php_version: None,
            generation: None,
            source: source.to_owned(),
            error,
        }
    }

    fn report(&self) -> String {
        if let Some(version) = &self.php_version {
            format!("PHP {version} ({})", self.source)
        } else if let Some(error) = &self.error {
            format!("{} ({error})", self.source)
        } else {
            self.source.clone()
        }
    }
}

impl DoctorBuilds {
    pub(super) fn inspect(
        config: &RiphtConfig,
        config_file: Option<&Path>,
        bundle: &RuntimeBundle,
        worker: Option<&Worker>,
    ) -> Self {
        let run =
            match resolve_php_config(config.app_root(), config_file, ConfigOverrides::default()) {
                Ok(config) => run_choice(&config),
                Err(error) => BuildChoice::unavailable(
                    "unavailable",
                    Some(settings_problem(error.as_ref()).to_string()),
                ),
            };
        let serve_id = worker
            .map(Worker::generation)
            .cloned()
            .or_else(|| RuntimeGenerationId::parse(bundle.root().file_name()?.to_str()?).ok());
        let serve_source = worker
            .and_then(|worker| selection_source(config, worker.generation()))
            .unwrap_or_else(|| {
                if worker.is_some() {
                    "from the running PHP executable".to_owned()
                } else {
                    "from the app's installed PHP build".to_owned()
                }
            });
        let serve = BuildChoice::selected(
            bundle.metadata().php_version(),
            serve_id.as_ref(),
            serve_source,
        );
        let cargo = cargo_choice(config.app_root(), bundle);
        let agreement = if [(&run, &serve), (&cargo, &serve)]
            .into_iter()
            .any(|(left, right)| differs(left, right))
        {
            "different"
        } else if run.error.is_some() || cargo.error.is_some() {
            "unavailable"
        } else if cargo.php_version.is_none() {
            "cargo_not_configured"
        } else if run.generation.is_some()
            && serve.generation.is_some()
            && cargo.generation.is_some()
        {
            "match"
        } else {
            "version_match"
        };
        Self {
            run,
            serve,
            cargo,
            agreement,
        }
    }

    pub(super) fn healthy(&self) -> bool {
        matches!(
            self.agreement,
            "match" | "version_match" | "cargo_not_configured"
        )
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

fn differs(left: &BuildChoice, right: &BuildChoice) -> bool {
    left.php_version
        .as_ref()
        .zip(right.php_version.as_ref())
        .is_some_and(|(left, right)| left != right)
        || left
            .generation
            .as_ref()
            .zip(right.generation.as_ref())
            .is_some_and(|(left, right)| left != right)
}

fn run_choice(config: &RiphtConfig) -> BuildChoice {
    match handoff::select_php(config) {
        Ok(PhpSelection::Builtin { explicit }) => BuildChoice::selected(
            ripht::execution::PHP_VERSION,
            None,
            if explicit {
                "from RIPHT_PHP_BUILD"
            } else {
                "built into Ripht"
            },
        ),
        Ok(selection) => {
            let Some((lease, source)) = described(&selection) else {
                unreachable!("installed PHP selection")
            };
            match php_version(&lease.path().join("prefix")) {
                Some(version) => BuildChoice::selected(&version, Some(lease.generation()), source),
                None => BuildChoice::unavailable(
                    "unavailable",
                    Some("The selected PHP build has no readable version.".into()),
                ),
            }
        }
        Err(error) => BuildChoice::unavailable("unavailable", Some(error.to_string())),
    }
}

fn selection_source(config: &RiphtConfig, id: &RuntimeGenerationId) -> Option<String> {
    let selection = handoff::select_php(config).ok()?;
    let (lease, source) = described(&selection)?;
    (lease.generation() == id).then_some(source)
}

fn described(
    selection: &PhpSelection<ripht::advanced::build::GenerationLease>,
) -> Option<(&ripht::advanced::build::GenerationLease, String)> {
    match selection {
        PhpSelection::Environment(lease) => Some((lease, "from RIPHT_PHP_BUILD".into())),
        PhpSelection::Project { file, build } => Some((build, format!("from {}", file.display()))),
        PhpSelection::GlobalDefault(lease) => Some((lease, "from your default".into())),
        PhpSelection::Builtin { .. } => None,
    }
}

fn cargo_choice(project: &Path, bundle: &RuntimeBundle) -> BuildChoice {
    if !project
        .ancestors()
        .any(|path| path.join("Cargo.toml").is_file())
    {
        return BuildChoice::unavailable("no Cargo project here", None);
    }
    match configured_cargo_choice(project, bundle) {
        Ok(choice) => choice,
        Err(error) => BuildChoice::unavailable(
            "unavailable",
            Some(if enabled("RIPHT_DEBUG") {
                format!("Ripht couldn't determine Cargo's PHP build. {error}")
            } else {
                "Ripht couldn't determine Cargo's PHP build. Check the project settings or run cargo check.".to_owned()
            }),
        ),
    }
}

fn configured_cargo_choice(
    project: &Path,
    bundle: &RuntimeBundle,
) -> Result<BuildChoice, Box<dyn std::error::Error>> {
    let settings = cargo_settings(project)?;
    let env = |key: &str| {
        settings
            .get(key)
            .map(|(value, _)| value.clone())
            .or_else(|| std::env::var_os(key))
    };
    let source = |key: &str| match settings.get(key) {
        Some((_, Some(file))) => format!(
            "from {}",
            file.strip_prefix(project).unwrap_or(file).display()
        ),
        _ => format!("from {key}"),
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let explicit = env(PHP_PREFIX_ENV).map(PathBuf::from);
    let mut generation = None;
    let (selected, origin) = if explicit.is_some() {
        (explicit, source(PHP_PREFIX_ENV))
    } else {
        match managed_php_prefix(home.as_deref(), env, |_| {})? {
            Some(selected) => {
                generation = Some(selected.generation);
                let origin = match selected.source {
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
                (Some(selected.prefix), origin)
            }
            None => (
                None,
                if env(PHP_VERSION_ENV).is_some() {
                    source(PHP_VERSION_ENV)
                } else {
                    "from the system PHP search".into()
                },
            ),
        }
    };
    let version = env(PHP_VERSION_ENV);
    let candidates = prefix_candidates(
        home.as_deref().and_then(Path::to_str),
        version.as_deref().and_then(|value| value.to_str()),
        selected.as_deref(),
    )?;
    let environment = if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "musl") {
        "musl"
    } else {
        ""
    };
    let prefix = select_php_prefix(
        std::env::consts::OS,
        std::env::consts::ARCH,
        environment,
        &candidates,
        query_libs,
    )
    .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let version = php_version(prefix.path())
        .ok_or_else(|| io::Error::other("Cargo's PHP build has no readable version"))?;
    if generation.is_none()
        && prefix.path().canonicalize()? == bundle.root().join("prefix").canonicalize()?
    {
        generation = bundle
            .root()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|id| RuntimeGenerationId::parse(id).ok());
    }
    Ok(BuildChoice::selected(&version, generation.as_ref(), origin))
}

type CargoSettings = BTreeMap<&'static str, (OsString, Option<PathBuf>)>;

fn cargo_settings(project: &Path) -> io::Result<CargoSettings> {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
    let directories = project
        .ancestors()
        .map(|path| path.join(".cargo"))
        .chain(cargo_home);
    let mut settings = BTreeMap::new();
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
        let content: DocumentMut = contents.parse().map_err(io::Error::other)?;
        let Some(env) = content.get("env").and_then(Item::as_table_like) else {
            continue;
        };
        for key in [
            PHP_PREFIX_ENV,
            BUILD_ENV,
            PROJECT_ENV,
            PHP_VERSION_ENV,
            STORE_ENV,
            HOME_ENV,
        ] {
            if settings.contains_key(key) {
                continue;
            }
            let Some(value) = env.get(key) else { continue };
            if let Some(value) = value.as_str() {
                let selected = match std::env::var_os(key) {
                    Some(value) => (value, None),
                    None => (value.into(), Some(file.clone())),
                };
                settings.insert(key, selected);
                continue;
            }
            let table = value.as_table_like().ok_or_else(|| {
                io::Error::other(format!("Cargo setting {key} has the wrong format"))
            })?;
            let force = table.get("force").and_then(Item::as_bool) == Some(true);
            if let Some(value) = std::env::var_os(key).filter(|_| !force) {
                settings.insert(key, (value, None));
                continue;
            }
            let value = table
                .get("value")
                .and_then(Item::as_str)
                .ok_or_else(|| io::Error::other(format!("Cargo setting {key} needs a value")))?;
            let relative = table.get("relative").and_then(Item::as_bool) == Some(true);
            let value = if relative {
                directory
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join(value)
                    .into_os_string()
            } else {
                value.into()
            };
            settings.insert(key, (value, Some(file.clone())));
        }
    }
    Ok(settings)
}
