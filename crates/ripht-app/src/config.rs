//! Typed application configuration and its source history.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use thiserror::Error;
use toml_edit::{Document, Item, Key, Table, TableLike, Value};

mod selection;

pub use selection::PhpSelection;

/// One setting accepted by `ripht.toml`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ConfigKey {
    /// The public directory below the selected application root.
    PublicRoot,
    /// The PHP front controller below the public directory.
    FrontController,
    /// The runtime bundle directory.
    BuildStore,
    /// The PHP build pinned by the project.
    PhpBuild,
    /// The listening address.
    Address,
    /// The number of PHP workers.
    Workers,
    /// Ordered function patterns included in request traces.
    TraceInclude,
    /// Ordered function patterns excluded from request traces.
    TraceExclude,
    /// How long a connection's pending write may go without completing.
    WriteTimeout,
}

/// The layer that supplied a configuration setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigSource {
    /// Built-in setting.
    Default,
    /// `ripht.toml` setting.
    File,
    /// Named process environment setting.
    Environment,
    /// Explicit command-line flag.
    Cli,
    /// Rust builder setting.
    Builder,
}

/// A one-based source position in a TOML file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceLocation {
    /// One-based line number.
    pub line: usize,
    /// One-based column number.
    pub column: usize,
}

/// A source without its potentially sensitive setting value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigSourceSite {
    /// The precedence layer.
    pub source: ConfigSource,
    /// The file containing a TOML setting, if applicable.
    pub file: Option<PathBuf>,
    /// The position of a TOML setting, if available.
    pub location: Option<SourceLocation>,
    variable: Option<OsString>,
}

impl ConfigSourceSite {
    fn new(source: ConfigSource) -> Self {
        Self {
            source,
            file: None,
            location: None,
            variable: None,
        }
    }

    fn environment(name: impl Into<OsString>) -> Self {
        Self {
            variable: Some(name.into()),
            ..Self::new(ConfigSource::Environment)
        }
    }

    fn file(path: &Path, location: Option<SourceLocation>) -> Self {
        Self {
            source: ConfigSource::File,
            file: Some(path.to_path_buf()),
            location,
            variable: None,
        }
    }
}

impl fmt::Display for ConfigSourceSite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.source {
            ConfigSource::Default => f.write_str("default"),
            ConfigSource::File => {
                if let Some(file) = &self.file {
                    let name = file.file_name().unwrap_or(file.as_os_str());
                    write!(f, "{}", name.to_string_lossy())?;
                }
                if let Some(location) = self.location {
                    write!(f, " line {}", location.line)?;
                }
                Ok(())
            }
            ConfigSource::Environment => match &self.variable {
                Some(name) => write!(f, "{}", name.to_string_lossy()),
                None => f.write_str("process environment"),
            },
            ConfigSource::Cli => f.write_str("command line"),
            ConfigSource::Builder => f.write_str("Rust override"),
        }
    }
}

/// The winning source and every source it replaced, oldest first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigOrigin {
    /// The source of the effective setting.
    winner: ConfigSourceSite,
    /// Sources overridden by the winner or earlier layers.
    overridden: Vec<ConfigSourceSite>,
}

impl ConfigOrigin {
    /// Returns the effective source.
    pub fn winner(&self) -> &ConfigSourceSite {
        &self.winner
    }

    /// Returns the sources replaced by later layers, oldest first.
    pub fn overridden(&self) -> &[ConfigSourceSite] {
        &self.overridden
    }

    fn default() -> Self {
        Self {
            winner: ConfigSourceSite::new(ConfigSource::Default),
            overridden: Vec::new(),
        }
    }

    fn replace(&mut self, winner: ConfigSourceSite) {
        self.overridden
            .push(std::mem::replace(&mut self.winner, winner));
    }
}

/// A setting that carries provenance without exposing values in `Debug`.
#[derive(Clone)]
struct Setting<T> {
    value: T,
    origin: ConfigOrigin,
}

impl<T> Setting<T> {
    fn new(value: T) -> Self {
        Self {
            value,
            origin: ConfigOrigin::default(),
        }
    }

    fn replace(&mut self, value: T, site: ConfigSourceSite) {
        self.value = value;
        self.origin.replace(site);
    }
}

/// Explicit settings supplied by a command or a Rust builder.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct ConfigOverrides {
    /// Application-root-relative public directory.
    pub public_root: Option<PathBuf>,
    /// Application-root-relative front controller.
    pub front_controller: Option<PathBuf>,
    /// Script path relative to the public root, set by the `--entry-script` flag.
    pub entry_script: Option<PathBuf>,
    /// Runtime bundle directory, relative to the invocation directory when not absolute.
    pub runtime_store: Option<PathBuf>,
    /// Listener address.
    pub address: Option<String>,
    /// Worker count.
    pub workers: Option<u32>,
    /// Ordered function patterns included in request traces.
    pub trace_include: Option<Vec<String>>,
    /// Ordered function patterns excluded from request traces.
    pub trace_exclude: Option<Vec<String>>,
    /// How long a connection's pending write may go without completing.
    pub write_timeout: Option<Duration>,
    /// Engine-start INI entries, each replacing an entry for the same directive.
    pub php_ini: Vec<(String, String)>,
}

impl fmt::Debug for ConfigOverrides {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigOverrides")
            .field("public_root", &self.public_root.is_some())
            .field("front_controller", &self.front_controller.is_some())
            .field("entry_script", &self.entry_script.is_some())
            .field("runtime_store", &self.runtime_store.is_some())
            .field("address", &self.address.is_some())
            .field("workers", &self.workers.is_some())
            .field("trace_include", &self.trace_include.is_some())
            .field("trace_exclude", &self.trace_exclude.is_some())
            .field("write_timeout", &self.write_timeout.is_some())
            .field("php_ini", &!self.php_ini.is_empty())
            .finish()
    }
}

/// A rejected configuration document, value, or path.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The selected application root or invocation directory is unavailable.
    #[error("configuration directory cannot be resolved: {kind:?} ({reason})")]
    Directory {
        /// Which directory failed.
        kind: ConfigDirectory,
        /// Operating system error category, without a raw path.
        reason: io::ErrorKind,
    },
    /// The selected configuration file cannot be read.
    #[error("configuration file {file:?} cannot be read ({reason})")]
    ReadFile {
        /// Selected file path.
        file: PathBuf,
        /// Operating system error category.
        reason: io::ErrorKind,
    },
    /// The TOML syntax is malformed.
    #[error("configuration file {file:?} has invalid TOML at {location:?}")]
    MalformedFile {
        /// Configuration file being parsed.
        file: PathBuf,
        /// Position reported by the parser, if available.
        location: Option<SourceLocation>,
    },
    /// The file contains a section or key outside the v1 schema.
    #[error("configuration file {file:?} has an unknown section or key at {location:?}")]
    UnknownKey {
        /// Configuration file being parsed.
        file: PathBuf,
        /// Position of the unsupported key.
        location: Option<SourceLocation>,
    },
    /// The file contains a section that is not a TOML table.
    #[error("configuration section in {file:?} must be a table at {location:?}")]
    InvalidSection {
        /// Configuration file being parsed.
        file: PathBuf,
        /// Position of the section.
        location: Option<SourceLocation>,
    },
    /// A known setting has the wrong type or an invalid value.
    #[error("invalid configuration value for {key:?} from {site:?}")]
    InvalidValue {
        /// The affected setting.
        key: ConfigKey,
        /// The source without its value.
        site: ConfigSourceSite,
    },
    /// A named environment setting was supplied more than once.
    #[error("environment setting for {key:?} was supplied more than once")]
    DuplicateEnvironment {
        /// The repeated setting.
        key: ConfigKey,
    },
    /// The front controller does not lie inside the selected public directory.
    #[error("front controller must be inside the public directory: {front_controller:?}")]
    FrontControllerOutsidePublic {
        /// Source of the selected front controller, without its value.
        front_controller: ConfigSourceSite,
    },
    /// Both script representations were set in one explicit layer.
    #[error("front controller and entry script cannot be set in the same layer")]
    ConflictingScripts,
    /// A `[php.ini]` value is not a TOML string.
    #[error(
        "configuration file {file:?}: [php.ini] {directive} must be a string at {location:?}; write {quoted}"
    )]
    PhpIniNotString {
        /// Configuration file being parsed.
        file: PathBuf,
        /// Position of the value.
        location: Option<SourceLocation>,
        /// The INI directive.
        directive: String,
        /// The entry written with its value quoted.
        quoted: String,
    },
    /// An absolute or non-UTF-8 runtime path cannot be serialized portably.
    #[error("configuration setting {key:?} cannot be serialized portably")]
    NotPortable {
        /// The affected setting.
        key: ConfigKey,
    },
}

impl ConfigError {
    /// Every stable error code returned by this type.
    pub const ALL_CODES: &[&'static str] = &[
        "config_directory_unavailable",
        "config_file_unreadable",
        "config_toml_invalid",
        "config_key_unknown",
        "config_section_invalid",
        "config_value_invalid",
        "config_environment_duplicate",
        "config_front_controller_outside_public",
        "config_scripts_conflict",
        "config_path_not_portable",
        "config_php_ini_not_string",
    ];

    /// Returns the stable code used by Ripht diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Directory { .. } => "config_directory_unavailable",
            Self::ReadFile { .. } => "config_file_unreadable",
            Self::MalformedFile { .. } => "config_toml_invalid",
            Self::UnknownKey { .. } => "config_key_unknown",
            Self::InvalidSection { .. } => "config_section_invalid",
            Self::InvalidValue { .. } => "config_value_invalid",
            Self::DuplicateEnvironment { .. } => "config_environment_duplicate",
            Self::FrontControllerOutsidePublic { .. } => "config_front_controller_outside_public",
            Self::ConflictingScripts => "config_scripts_conflict",
            Self::NotPortable { .. } => "config_path_not_portable",
            Self::PhpIniNotString { .. } => "config_php_ini_not_string",
        }
    }
}

/// A directory required to resolve configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigDirectory {
    /// Selected application root.
    Application,
    /// Command invocation directory.
    Invocation,
}

/// Immutable, validated configuration for one selected application root.
#[derive(Clone)]
pub struct RiphtConfig {
    app_root: PathBuf,
    config_file: Option<PathBuf>,
    public: Setting<PathBuf>,
    front_controller: Setting<PathBuf>,
    runtime_store: Setting<PathBuf>,
    php_build: Setting<Option<String>>,
    runtime_store_path: PathBuf,
    address: Setting<String>,
    workers: Setting<NonZeroU32>,
    trace_include: Setting<Vec<String>>,
    trace_exclude: Setting<Vec<String>>,
    write_timeout: Setting<Option<Duration>>,
    php_ini: Vec<(String, Setting<String>)>,
}

impl fmt::Debug for RiphtConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RiphtConfig")
            .field("public", &self.public.origin)
            .field("front_controller", &self.front_controller.origin)
            .field("runtime_store", &self.runtime_store.origin)
            .field("php_build", &self.php_build.origin)
            .field("address", &self.address.origin)
            .field("workers", &self.workers.origin)
            .field("trace_include", &self.trace_include.origin)
            .field("trace_exclude", &self.trace_exclude.origin)
            .field("write_timeout", &self.write_timeout.origin)
            .field(
                "php_ini",
                &self
                    .php_ini
                    .iter()
                    .map(|(name, setting)| (name, &setting.origin))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl RiphtConfig {
    /// Loads the application's file and the current Ripht environment settings.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        Self::builder(path)
            .discover_ancestor_config(std::env::home_dir())
            .environment(std::env::vars_os())
            .build()
    }

    /// Builds configuration for an application with explicit layers.
    pub fn builder(path: impl Into<PathBuf>) -> ConfigBuilder {
        ConfigBuilder::new(path, ".")
    }

    /// Returns the canonical selected application root.
    pub fn app_root(&self) -> &Path {
        &self.app_root
    }

    /// Returns the configuration file loaded for this application.
    pub fn config_file(&self) -> Option<&Path> {
        self.config_file.as_deref()
    }

    /// Returns the public directory relative to the application root.
    pub fn public_root(&self) -> &Path {
        &self.public.value
    }

    /// Returns the front controller relative to the application root.
    pub fn front_controller(&self) -> &Path {
        &self.front_controller.value
    }

    /// Returns the runtime store relative to its source directory, or absolute.
    pub fn runtime_store_path(&self) -> &Path {
        &self.runtime_store_path
    }

    /// Returns the listener address.
    pub fn address(&self) -> &str {
        &self.address.value
    }

    /// Returns the nonzero worker count.
    pub fn workers(&self) -> NonZeroU32 {
        self.workers.value
    }

    /// Returns the ordered function patterns included in request traces.
    pub fn trace_includes(&self) -> &[String] {
        &self.trace_include.value
    }

    /// Returns the ordered function patterns excluded from request traces.
    pub fn trace_excludes(&self) -> &[String] {
        &self.trace_exclude.value
    }

    /// Returns how long a connection's pending write may go without
    /// completing before the server closes it; unset unless configured.
    pub fn write_timeout(&self) -> Option<Duration> {
        self.write_timeout.value
    }

    /// Returns the engine-start INI entries as directive, value and origin, in
    /// the order each directive was first set.
    ///
    /// PHP reads them before it starts, after `php.ini`, `PHPRC` and
    /// `PHP_INI_SCAN_DIR`, so they win over all three. A directive set in
    /// `[php.ini]` is replaced by a Rust entry ([`ConfigBuilder::overrides`] or
    /// [`with_php_ini`](Self::with_php_ini)), and both by a command-line entry
    /// ([`ConfigBuilder::cli`]).
    pub fn php_ini(&self) -> impl Iterator<Item = (&str, &str, &ConfigOrigin)> {
        self.php_ini
            .iter()
            .map(|(name, setting)| (name.as_str(), setting.value.as_str(), &setting.origin))
    }

    /// Sets an engine-start INI entry as a Rust override: it replaces a
    /// `[php.ini]` or earlier Rust entry for the same directive, and a
    /// command-line entry keeps winning over it.
    #[must_use]
    pub fn with_php_ini(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        let site = ConfigSourceSite::new(ConfigSource::Builder);
        match self.php_ini.iter_mut().find(|(known, _)| *known == name) {
            Some((_, setting)) if setting.origin.winner.source == ConfigSource::Cli => {
                setting.origin.overridden.push(site);
            }
            _ => set_php_ini(&mut self.php_ini, name, value.into(), site),
        }
        self
    }

    /// Returns the winning source and overridden-source history for one setting.
    pub fn origin(&self, key: ConfigKey) -> &ConfigOrigin {
        match key {
            ConfigKey::PublicRoot => &self.public.origin,
            ConfigKey::FrontController => &self.front_controller.origin,
            ConfigKey::BuildStore => &self.runtime_store.origin,
            ConfigKey::PhpBuild => &self.php_build.origin,
            ConfigKey::Address => &self.address.origin,
            ConfigKey::Workers => &self.workers.origin,
            ConfigKey::TraceInclude => &self.trace_include.origin,
            ConfigKey::TraceExclude => &self.trace_exclude.origin,
            ConfigKey::WriteTimeout => &self.write_timeout.origin,
        }
    }

    /// Serializes only portable setting values, without roots or source metadata.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        let public = portable_path(&self.public.value, ConfigKey::PublicRoot)?;
        let front_controller =
            portable_path(&self.front_controller.value, ConfigKey::FrontController)?;
        let runtime_store = portable_path(&self.runtime_store.value, ConfigKey::BuildStore)?;
        let trace_include = toml_string_array(&self.trace_include.value);
        let trace_exclude = toml_string_array(&self.trace_exclude.value);
        let write_timeout = self
            .write_timeout
            .value
            .map_or_else(String::new, |timeout| {
                format!(
                    "write_timeout = {}\n",
                    Value::from(format_duration(timeout))
                )
            });

        let mut config = format!(
            "[app]\npublic = {}\nfront_controller = {}\n\n[runtime]\nstore = {}\n\n[serve]\naddress = {}\nworkers = {}\n{}\n[serve.trace]\ninclude = {}\nexclude = {}\n",
            Value::from(public),
            Value::from(front_controller),
            Value::from(runtime_store),
            Value::from(self.address.value.as_str()),
            self.workers.value,
            write_timeout,
            trace_include,
            trace_exclude,
        );
        if let Some(build) = &self.php_build.value {
            config.push_str(&format!(
                "\n[php]\nbuild = {}\n",
                Value::from(build.as_str())
            ));
        }
        if !self.php_ini.is_empty() {
            config.push_str("\n[php.ini]\n");
            for (name, setting) in &self.php_ini {
                config.push_str(&format!(
                    "{} = {}\n",
                    Key::new(name.as_str()),
                    Value::from(setting.value.as_str())
                ));
            }
        }
        Ok(config)
    }
}

/// Builds configuration through defaults, file, environment, CLI, and Rust overrides.
pub struct ConfigBuilder {
    app_root: PathBuf,
    invocation_dir: PathBuf,
    config_file: Option<PathBuf>,
    config_search_home: Option<PathBuf>,
    environment: Vec<(OsString, OsString)>,
    cli: ConfigOverrides,
    builder: ConfigOverrides,
}

impl ConfigBuilder {
    /// Selects the application root and the command invocation directory.
    pub fn new(app_root: impl Into<PathBuf>, invocation_dir: impl Into<PathBuf>) -> Self {
        Self {
            app_root: app_root.into(),
            invocation_dir: invocation_dir.into(),
            config_file: None,
            config_search_home: None,
            environment: Vec::new(),
            cli: ConfigOverrides::default(),
            builder: ConfigOverrides::default(),
        }
    }

    /// Selects a required file relative to the invocation directory; `None` discovers an optional file.
    pub fn config_file(mut self, path: Option<PathBuf>) -> Self {
        self.config_file = path;
        self
    }

    /// Includes parent directories through `home` when the application is inside it.
    pub fn discover_ancestor_config(mut self, home: Option<PathBuf>) -> Self {
        self.config_search_home = home;
        self
    }

    /// Supplies the named process environment for deterministic resolution.
    pub fn environment(mut self, values: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        self.environment = values.into_iter().collect();
        self
    }

    /// Supplies only explicitly present command-line flags.
    pub fn cli(mut self, overrides: ConfigOverrides) -> Self {
        self.cli = overrides;
        self
    }

    /// Supplies the highest-precedence Rust settings.
    pub fn overrides(mut self, overrides: ConfigOverrides) -> Self {
        self.builder = overrides;
        self
    }

    /// Validates every layer and produces an immutable configuration.
    pub fn build(self) -> Result<RiphtConfig, ConfigError> {
        self.build_config(false)
    }

    /// Reads the project PHP pin and runtime store settings for PHP CLI execution.
    pub fn build_php_selection(mut self) -> Result<RiphtConfig, ConfigError> {
        self.environment
            .retain(|(key, _)| environment_key(key) == Some(ConfigKey::BuildStore));
        self.cli = ConfigOverrides {
            runtime_store: self.cli.runtime_store,
            ..ConfigOverrides::default()
        };
        self.builder = ConfigOverrides {
            runtime_store: self.builder.runtime_store,
            ..ConfigOverrides::default()
        };
        self.build_config(true)
    }

    fn build_config(mut self, php_selection_only: bool) -> Result<RiphtConfig, ConfigError> {
        let invocation_dir = resolve_directory(&self.invocation_dir, ConfigDirectory::Invocation)?;
        let app_path = resolve_from(&invocation_dir, &self.app_root);
        let app_root = if app_path == invocation_dir {
            invocation_dir.clone()
        } else {
            resolve_directory(&app_path, ConfigDirectory::Application)?
        };
        let path = match &self.config_file {
            Some(path) => Some(resolve_from(&invocation_dir, path)),
            None => discover_config_file(&app_root, self.config_search_home.as_deref())?,
        };

        let mut settings = Settings::default();
        if let Some(path) = &path {
            let contents = fs::read_to_string(path).map_err(|error| ConfigError::ReadFile {
                file: path.clone(),
                reason: error.kind(),
            })?;
            let file = parse_file(&contents, path, php_selection_only)?;
            settings.apply_file(file, path)?;
            settings.validate_paths()?;
        }

        settings.apply_environment(self.environment)?;
        let cli_php_ini = std::mem::take(&mut self.cli.php_ini);
        settings.apply_overrides(self.cli, ConfigSource::Cli)?;
        settings.apply_overrides(self.builder, ConfigSource::Builder)?;
        // `-d` wins over Rust entries, as php-cli puts it over php.ini.
        settings.apply_php_ini(cli_php_ini, ConfigSource::Cli);
        settings.validate_paths()?;

        let runtime_store_path = if settings.runtime_store.value.is_absolute() {
            settings.runtime_store.value.clone()
        } else {
            let base = settings
                .runtime_store
                .origin
                .winner
                .file
                .as_ref()
                .and_then(|file| file.parent())
                .unwrap_or(&invocation_dir);
            base.join(&settings.runtime_store.value)
        };

        Ok(RiphtConfig {
            app_root,
            config_file: path,
            public: settings.public,
            front_controller: settings.front_controller,
            runtime_store: settings.runtime_store,
            php_build: settings.php_build,
            runtime_store_path,
            address: settings.address,
            workers: settings.workers,
            trace_include: settings.trace_include,
            trace_exclude: settings.trace_exclude,
            write_timeout: settings.write_timeout,
            php_ini: settings.php_ini,
        })
    }
}

struct Settings {
    public: Setting<PathBuf>,
    front_controller: Setting<PathBuf>,
    runtime_store: Setting<PathBuf>,
    php_build: Setting<Option<String>>,
    address: Setting<String>,
    workers: Setting<NonZeroU32>,
    trace_include: Setting<Vec<String>>,
    trace_exclude: Setting<Vec<String>>,
    write_timeout: Setting<Option<Duration>>,
    php_ini: Vec<(String, Setting<String>)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            public: Setting::new(PathBuf::from("public")),
            front_controller: Setting::new(PathBuf::from("public/index.php")),
            runtime_store: Setting::new(PathBuf::from(".ripht/runtime/default")),
            php_build: Setting::new(None),
            address: Setting::new(String::from("127.0.0.1:8747")),
            workers: Setting::new(NonZeroU32::MIN),
            trace_include: Setting::new(Vec::new()),
            trace_exclude: Setting::new(Vec::new()),
            write_timeout: Setting::new(None),
            php_ini: Vec::new(),
        }
    }
}

impl Settings {
    fn apply_file(&mut self, file: Vec<FileSetting>, path: &Path) -> Result<(), ConfigError> {
        for setting in file {
            let site = ConfigSourceSite::file(path, setting.location);
            match setting.value {
                FileValue::Public(value) => self.set_public(value, site)?,
                FileValue::FrontController(value) => self.set_front_controller(value, site)?,
                FileValue::BuildStore(value) => self.set_runtime_store(value, site)?,
                FileValue::PhpBuild(value) => self.php_build.replace(Some(value), site),
                FileValue::Address(value) => self.set_address(value, site)?,
                FileValue::Workers(value) => self.set_workers(value, site)?,
                FileValue::TraceInclude(value) => self.set_trace_include(value, site)?,
                FileValue::TraceExclude(value) => self.set_trace_exclude(value, site)?,
                FileValue::WriteTimeout(value) => self.set_write_timeout(value, site)?,
                FileValue::PhpIni { name, value } => {
                    set_php_ini(&mut self.php_ini, name, value, site)
                }
            }
        }

        Ok(())
    }

    fn apply_environment(
        &mut self,
        environment: Vec<(OsString, OsString)>,
    ) -> Result<(), ConfigError> {
        let mut seen = HashSet::new();
        for (name, value) in environment {
            let Some(key) = environment_key(&name) else {
                continue;
            };
            if !seen.insert(key) {
                return Err(ConfigError::DuplicateEnvironment { key });
            }

            let site = ConfigSourceSite::environment(name);
            match key {
                ConfigKey::PublicRoot => self.set_public(PathBuf::from(value), site)?,
                ConfigKey::FrontController => {
                    self.set_front_controller(PathBuf::from(value), site)?
                }
                ConfigKey::BuildStore => self.set_runtime_store(PathBuf::from(value), site)?,
                ConfigKey::PhpBuild => unreachable!("PHP selection resolves its own override"),
                ConfigKey::Address => {
                    self.set_address(os_string(value, ConfigKey::Address, &site)?, site)?
                }
                ConfigKey::Workers => {
                    let workers = os_string(value, ConfigKey::Workers, &site)?
                        .parse()
                        .map_err(|_| invalid(ConfigKey::Workers, &site))?;
                    self.set_workers(workers, site)?;
                }
                ConfigKey::TraceInclude => {
                    let patterns = environment_patterns(value, key, &site)?;
                    self.set_trace_include(patterns, site)?;
                }
                ConfigKey::TraceExclude => {
                    let patterns = environment_patterns(value, key, &site)?;
                    self.set_trace_exclude(patterns, site)?;
                }
                ConfigKey::WriteTimeout => {
                    let timeout = parse_duration(&os_string(value, key, &site)?)
                        .ok_or_else(|| invalid(key, &site))?;
                    self.set_write_timeout(timeout, site)?;
                }
            }
        }

        Ok(())
    }

    fn apply_overrides(
        &mut self,
        overrides: ConfigOverrides,
        source: ConfigSource,
    ) -> Result<(), ConfigError> {
        if overrides.front_controller.is_some() && overrides.entry_script.is_some() {
            return Err(ConfigError::ConflictingScripts);
        }

        let site = ConfigSourceSite::new(source);
        if let Some(value) = overrides.public_root {
            self.set_public(value, site.clone())?;
        }
        if let Some(value) = overrides.front_controller {
            self.set_front_controller(value, site.clone())?;
        }
        if let Some(value) = overrides.entry_script {
            if !valid_script_path(&value) {
                return Err(invalid(ConfigKey::FrontController, &site));
            }
            self.set_front_controller(self.public.value.join(value), site.clone())?;
        }
        if let Some(value) = overrides.runtime_store {
            self.set_runtime_store(value, site.clone())?;
        }
        if let Some(value) = overrides.address {
            self.set_address(value, site.clone())?;
        }
        if let Some(value) = overrides.workers {
            self.set_workers(value, site.clone())?;
        }
        if let Some(value) = overrides.trace_include {
            self.set_trace_include(value, site.clone())?;
        }
        if let Some(value) = overrides.trace_exclude {
            self.set_trace_exclude(value, site.clone())?;
        }
        if let Some(value) = overrides.write_timeout {
            self.set_write_timeout(value, site)?;
        }
        self.apply_php_ini(overrides.php_ini, source);

        Ok(())
    }

    fn apply_php_ini(&mut self, entries: Vec<(String, String)>, source: ConfigSource) {
        for (name, value) in entries {
            set_php_ini(
                &mut self.php_ini,
                name,
                value,
                ConfigSourceSite::new(source),
            );
        }
    }

    fn set_public(&mut self, value: PathBuf, site: ConfigSourceSite) -> Result<(), ConfigError> {
        if !valid_relative_path(&value) {
            return Err(invalid(ConfigKey::PublicRoot, &site));
        }
        let value = normalized_relative_path(&value);
        if self.front_controller.origin.winner.source == ConfigSource::Default {
            self.front_controller.value = normalized_relative_path(&value.join("index.php"));
        }
        self.public.replace(value, site);
        Ok(())
    }

    fn set_front_controller(
        &mut self,
        value: PathBuf,
        site: ConfigSourceSite,
    ) -> Result<(), ConfigError> {
        if !valid_script_path(&value) {
            return Err(invalid(ConfigKey::FrontController, &site));
        }
        self.front_controller
            .replace(normalized_relative_path(&value), site);
        Ok(())
    }

    fn set_runtime_store(
        &mut self,
        value: PathBuf,
        site: ConfigSourceSite,
    ) -> Result<(), ConfigError> {
        if value.as_os_str().is_empty() || value.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(invalid(ConfigKey::BuildStore, &site));
        }
        self.runtime_store.replace(value, site);
        Ok(())
    }

    fn set_address(&mut self, value: String, site: ConfigSourceSite) -> Result<(), ConfigError> {
        if !valid_address(&value) {
            return Err(invalid(ConfigKey::Address, &site));
        }
        self.address.replace(value, site);
        Ok(())
    }

    fn set_workers(&mut self, value: u32, site: ConfigSourceSite) -> Result<(), ConfigError> {
        let Some(value) = NonZeroU32::new(value) else {
            return Err(invalid(ConfigKey::Workers, &site));
        };
        self.workers.replace(value, site);
        Ok(())
    }

    fn set_trace_include(
        &mut self,
        value: Vec<String>,
        site: ConfigSourceSite,
    ) -> Result<(), ConfigError> {
        if !valid_trace_patterns(&value) {
            return Err(invalid(ConfigKey::TraceInclude, &site));
        }
        self.trace_include.replace(value, site);
        Ok(())
    }

    fn set_trace_exclude(
        &mut self,
        value: Vec<String>,
        site: ConfigSourceSite,
    ) -> Result<(), ConfigError> {
        if !valid_trace_patterns(&value) {
            return Err(invalid(ConfigKey::TraceExclude, &site));
        }
        self.trace_exclude.replace(value, site);
        Ok(())
    }

    fn set_write_timeout(
        &mut self,
        value: Duration,
        site: ConfigSourceSite,
    ) -> Result<(), ConfigError> {
        if value.is_zero()
            || !value.subsec_nanos().is_multiple_of(1_000_000)
            || std::time::Instant::now().checked_add(value).is_none()
        {
            return Err(invalid(ConfigKey::WriteTimeout, &site));
        }
        self.write_timeout.replace(Some(value), site);
        Ok(())
    }

    fn validate_paths(&self) -> Result<(), ConfigError> {
        let script = if self.public.value == Path::new(".") {
            Some(self.front_controller.value.as_path())
        } else {
            self.front_controller
                .value
                .strip_prefix(&self.public.value)
                .ok()
        };
        if !script.is_some_and(valid_script_path) {
            return Err(ConfigError::FrontControllerOutsidePublic {
                front_controller: self.front_controller.origin.winner.clone(),
            });
        }

        Ok(())
    }
}

struct FileSetting {
    value: FileValue,
    location: Option<SourceLocation>,
}

enum FileValue {
    Public(PathBuf),
    FrontController(PathBuf),
    BuildStore(PathBuf),
    PhpBuild(String),
    Address(String),
    Workers(u32),
    TraceInclude(Vec<String>),
    TraceExclude(Vec<String>),
    WriteTimeout(Duration),
    PhpIni { name: String, value: String },
}

fn set_php_ini(
    entries: &mut Vec<(String, Setting<String>)>,
    name: String,
    value: String,
    site: ConfigSourceSite,
) {
    match entries.iter_mut().find(|(known, _)| *known == name) {
        Some((_, setting)) => setting.replace(value, site),
        None => entries.push((
            name,
            Setting {
                value,
                origin: ConfigOrigin {
                    winner: site,
                    overridden: Vec::new(),
                },
            },
        )),
    }
}

fn parse_file(
    contents: &str,
    path: &Path,
    php_selection_only: bool,
) -> Result<Vec<FileSetting>, ConfigError> {
    let document =
        Document::parse(contents.to_owned()).map_err(|error| ConfigError::MalformedFile {
            file: path.to_path_buf(),
            location: error.span().map(|span| locate(contents, span.start)),
        })?;
    let mut settings = Vec::new();
    for (section, item) in document.iter() {
        if php_selection_only && !matches!(section, "php" | "runtime") {
            continue;
        }
        if !matches!(section, "app" | "php" | "runtime" | "serve") {
            return Err(ConfigError::UnknownKey {
                file: path.to_path_buf(),
                location: key_location(document.as_table(), section, contents),
            });
        }
        let table = item.as_table().ok_or_else(|| ConfigError::InvalidSection {
            file: path.to_path_buf(),
            location: item.span().map(|span| locate(contents, span.start)),
        })?;
        parse_section(
            section,
            table,
            contents,
            path,
            php_selection_only,
            &mut settings,
        )?;
    }

    Ok(settings)
}

fn parse_section(
    section: &str,
    table: &Table,
    contents: &str,
    path: &Path,
    php_selection_only: bool,
    settings: &mut Vec<FileSetting>,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let location = item
            .span()
            .or_else(|| table.get_key_value(name).and_then(|(key, _)| key.span()))
            .map(|span| locate(contents, span.start));
        if section == "serve" && name == "trace" {
            let trace = item.as_table().ok_or_else(|| ConfigError::InvalidSection {
                file: path.to_path_buf(),
                location,
            })?;
            parse_trace_section(trace, contents, path, settings)?;
            continue;
        }
        if section == "php" && name == "ini" {
            let ini = item
                .as_table_like()
                .ok_or_else(|| ConfigError::InvalidSection {
                    file: path.to_path_buf(),
                    location,
                })?;
            if !php_selection_only {
                parse_php_ini_table(ini, &[], contents, path, settings)?;
            }
            continue;
        }

        let key = match (section, name) {
            ("app", "public") => ConfigKey::PublicRoot,
            ("app", "front_controller") => ConfigKey::FrontController,
            ("runtime", "store") => ConfigKey::BuildStore,
            ("php", "build") => ConfigKey::PhpBuild,
            ("serve", "address") => ConfigKey::Address,
            ("serve", "workers") => ConfigKey::Workers,
            ("serve", "write_timeout") => ConfigKey::WriteTimeout,
            _ => {
                return Err(ConfigError::UnknownKey {
                    file: path.to_path_buf(),
                    location: key_location(table, name, contents),
                });
            }
        };
        let source = ConfigSourceSite::file(path, location);
        let value = match key {
            ConfigKey::PublicRoot => {
                FileValue::Public(PathBuf::from(string_item(item, key, &source)?))
            }
            ConfigKey::FrontController => {
                FileValue::FrontController(PathBuf::from(string_item(item, key, &source)?))
            }
            ConfigKey::BuildStore => {
                FileValue::BuildStore(PathBuf::from(string_item(item, key, &source)?))
            }
            ConfigKey::PhpBuild => {
                let build = string_item(item, key, &source)?;
                if build.trim().is_empty() || build == "builtin" {
                    return Err(invalid(key, &source));
                }
                FileValue::PhpBuild(build.to_owned())
            }
            ConfigKey::Address => FileValue::Address(string_item(item, key, &source)?.to_owned()),
            ConfigKey::Workers => {
                let number = item.as_integer().ok_or_else(|| invalid(key, &source))?;
                FileValue::Workers(u32::try_from(number).map_err(|_| invalid(key, &source))?)
            }
            ConfigKey::WriteTimeout => FileValue::WriteTimeout(
                parse_duration(string_item(item, key, &source)?)
                    .ok_or_else(|| invalid(key, &source))?,
            ),
            ConfigKey::TraceInclude | ConfigKey::TraceExclude => {
                unreachable!("trace patterns are parsed from the nested trace table")
            }
        };
        settings.push(FileSetting { value, location });
    }

    Ok(())
}

fn parse_trace_section(
    table: &Table,
    contents: &str,
    path: &Path,
    settings: &mut Vec<FileSetting>,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let location = item
            .span()
            .or_else(|| table.get_key_value(name).and_then(|(key, _)| key.span()))
            .map(|span| locate(contents, span.start));
        let key = match name {
            "include" => ConfigKey::TraceInclude,
            "exclude" => ConfigKey::TraceExclude,
            _ => {
                return Err(ConfigError::UnknownKey {
                    file: path.to_path_buf(),
                    location: key_location(table, name, contents),
                });
            }
        };
        let source = ConfigSourceSite::file(path, location);
        let value = string_array_item(item, key, &source)?;
        let value = match key {
            ConfigKey::TraceInclude => FileValue::TraceInclude(value),
            ConfigKey::TraceExclude => FileValue::TraceExclude(value),
            _ => unreachable!("trace table accepts only trace pattern keys"),
        };
        settings.push(FileSetting { value, location });
    }

    Ok(())
}

/// Reads `[php.ini]`, naming a nested table's entries by their dotted path, as
/// `opcache.enable = "1"` nests `enable` under `opcache` in TOML.
fn parse_php_ini_table(
    table: &dyn TableLike,
    parents: &[&str],
    contents: &str,
    path: &Path,
    settings: &mut Vec<FileSetting>,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let segments = [parents, &[name]].concat();
        if let Some(nested) = item.as_table_like() {
            parse_php_ini_table(nested, &segments, contents, path, settings)?;
            continue;
        }
        let location = item
            .span()
            .or_else(|| table.get_key_value(name).and_then(|(key, _)| key.span()))
            .map(|span| locate(contents, span.start));
        let directive = segments.join(".");
        let Some(value) = item.as_str() else {
            let written = item.as_value().map_or_else(
                || item.to_string(),
                |value| value.clone().decorated("", "").to_string(),
            );
            let key = segments
                .iter()
                .map(|segment| Key::new(*segment).to_string())
                .collect::<Vec<_>>()
                .join(".");
            return Err(ConfigError::PhpIniNotString {
                file: path.to_path_buf(),
                location,
                directive,
                quoted: format!("{key} = {}", Value::from(written.trim())),
            });
        };
        settings.push(FileSetting {
            value: FileValue::PhpIni {
                name: directive,
                value: value.to_owned(),
            },
            location,
        });
    }

    Ok(())
}

fn string_array_item(
    item: &Item,
    key: ConfigKey,
    source: &ConfigSourceSite,
) -> Result<Vec<String>, ConfigError> {
    item.as_array()
        .ok_or_else(|| invalid(key, source))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| invalid(key, source))
        })
        .collect()
}

fn string_item<'a>(
    item: &'a Item,
    key: ConfigKey,
    source: &ConfigSourceSite,
) -> Result<&'a str, ConfigError> {
    item.as_str().ok_or_else(|| invalid(key, source))
}

fn key_location(table: &Table, key: &str, contents: &str) -> Option<SourceLocation> {
    table
        .get_key_value(key)
        .and_then(|(key, _)| key.span())
        .map(|span| locate(contents, span.start))
}

fn locate(contents: &str, offset: usize) -> SourceLocation {
    let before = &contents[..offset];
    SourceLocation {
        line: before.bytes().filter(|byte| *byte == b'\n').count() + 1,
        column: before
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count()
            + 1,
    }
}

fn os_string(
    value: OsString,
    key: ConfigKey,
    source: &ConfigSourceSite,
) -> Result<String, ConfigError> {
    value.into_string().map_err(|_| invalid(key, source))
}

fn environment_key(name: &OsStr) -> Option<ConfigKey> {
    match name.to_str()? {
        "RIPHT_APP_PUBLIC" => Some(ConfigKey::PublicRoot),
        "RIPHT_APP_FRONT_CONTROLLER" => Some(ConfigKey::FrontController),
        "RIPHT_RUNTIME_STORE" => Some(ConfigKey::BuildStore),
        "RIPHT_SERVE_ADDRESS" => Some(ConfigKey::Address),
        "RIPHT_SERVE_WORKERS" => Some(ConfigKey::Workers),
        "RIPHT_SERVE_TRACE_INCLUDE" => Some(ConfigKey::TraceInclude),
        "RIPHT_SERVE_TRACE_EXCLUDE" => Some(ConfigKey::TraceExclude),
        "RIPHT_SERVE_WRITE_TIMEOUT" => Some(ConfigKey::WriteTimeout),
        _ => None,
    }
}

fn environment_patterns(
    value: OsString,
    key: ConfigKey,
    source: &ConfigSourceSite,
) -> Result<Vec<String>, ConfigError> {
    let value = os_string(value, key, source)?;
    serde_json::from_str(&value).map_err(|_| invalid(key, source))
}

/// Reads a `ripht.toml` duration: a whole number of `ms`, `s`, `m` or `h`, as
/// `30s`.
pub fn parse_duration(value: &str) -> Option<Duration> {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = value.split_at(digits);
    let number: u64 = number.parse().ok()?;
    match unit {
        "ms" => Some(Duration::from_millis(number)),
        "s" => Some(Duration::from_secs(number)),
        "m" => number.checked_mul(60).map(Duration::from_secs),
        "h" => number.checked_mul(3600).map(Duration::from_secs),
        _ => None,
    }
}

/// Writes a whole-millisecond duration in the largest unit that holds it exactly.
fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if duration.subsec_millis() != 0 {
        format!("{}ms", duration.as_millis())
    } else if seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn valid_trace_patterns(patterns: &[String]) -> bool {
    patterns
        .iter()
        .all(|pattern| !pattern.is_empty() && !pattern.contains('\0'))
}

fn toml_string_array(patterns: &[String]) -> toml_edit::Array {
    let mut values = toml_edit::Array::new();
    values.extend(patterns.iter().map(String::as_str));
    values
}

fn valid_relative_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    !bytes.contains(&0)
        && !bytes.contains(&b'\\')
        && !windows_drive_prefix(bytes)
        && !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

fn valid_script_path(path: &Path) -> bool {
    valid_relative_path(path)
        && path
            .components()
            .any(|component| matches!(component, Component::Normal(_)))
}

fn normalized_relative_path(path: &Path) -> PathBuf {
    let result = path
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .collect::<PathBuf>();
    if result.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        result
    }
}

fn valid_address(address: &str) -> bool {
    let Some((host, port)) = address.rsplit_once(':') else {
        return false;
    };
    let host = if host.starts_with('[') && host.ends_with(']') {
        &host[1..host.len() - 1]
    } else if host.contains([':', '[', ']']) {
        return false;
    } else {
        host
    };

    !host.is_empty()
        && !host.chars().any(char::is_whitespace)
        && !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn portable_path(path: &Path, key: ConfigKey) -> Result<&str, ConfigError> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if path.is_absolute() || bytes.contains(&b'\\') || windows_drive_prefix(bytes) {
        return Err(ConfigError::NotPortable { key });
    }
    path.to_str().ok_or(ConfigError::NotPortable { key })
}

fn windows_drive_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn resolve_directory(path: &Path, kind: ConfigDirectory) -> Result<PathBuf, ConfigError> {
    let path = path
        .canonicalize()
        .map_err(|error| ConfigError::Directory {
            kind,
            reason: error.kind(),
        })?;
    if !path.is_dir() {
        return Err(ConfigError::Directory {
            kind,
            reason: io::ErrorKind::NotADirectory,
        });
    }

    Ok(path)
}

fn discover_config_file(
    app_root: &Path,
    home: Option<&Path>,
) -> Result<Option<PathBuf>, ConfigError> {
    let home = home
        .filter(|path| path.is_absolute())
        .and_then(|path| path.canonicalize().ok());
    let boundary = home
        .as_deref()
        .filter(|path| app_root.starts_with(path))
        .unwrap_or(app_root);
    for directory in app_root.ancestors() {
        let file = directory.join("ripht.toml");
        match fs::symlink_metadata(&file) {
            Ok(_) => return Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(ConfigError::ReadFile {
                    file,
                    reason: error.kind(),
                });
            }
        }
        if directory == boundary {
            break;
        }
    }
    Ok(None)
}

fn resolve_from(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn invalid(key: ConfigKey, source: &ConfigSourceSite) -> ConfigError {
    ConfigError::InvalidValue {
        key,
        site: source.clone(),
    }
}
