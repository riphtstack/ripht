//! Typed `ripht.toml` configuration, `RIPHT_*` environment overrides, and
//! per-setting source history.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use thiserror::Error;
use toml_edit::{Document, Item, Key, TableLike, Value};

use crate::entrypoint::discover_from_root;
use crate::{EntrypointPolicy, Redactor};

mod selection;

pub use selection::PhpSelection;

/// Identifies one setting managed by [`Config`].
///
/// Pass a `ConfigKey` to [`Config::origin`] to inspect which layer
/// supplied a setting's effective value and which layers it replaced.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ConfigKey {
    /// `[app] public` — public web directory relative to the app root
    /// (default: the first of `public`, `web`, `htdocs` and `www` that holds an
    /// `index.php`, or `public`; env override: `RIPHT_APP_PUBLIC`).
    PublicRoot,
    /// `[app] front_controller` — PHP front controller inside the public
    /// directory (default: `<public>/index.php`, env override:
    /// `RIPHT_APP_FRONT_CONTROLLER`).
    FrontController,
    /// `[build] store` — directory where the project stores PHP runtime
    /// builds (default: none, env override:
    /// `RIPHT_BUILD_STORE`).
    BuildStore,
    /// `[php] build` — PHP build pinned by the project (default: none;
    /// overridden via `RIPHT_PHP_BUILD` in [`PhpSelection::resolve`]).
    PhpBuild,
    /// `[serve] address` — IP address and port the HTTP server listens on
    /// (default: `127.0.0.1:8747`, env override: `RIPHT_SERVE_ADDRESS`).
    Address,
    /// `[serve] workers` — number of PHP worker processes (default: `1`,
    /// env override: `RIPHT_SERVE_WORKERS`).
    Workers,
    /// `[serve.trace] include` — ordered function patterns included in request
    /// traces (default: `[]`, env override: `RIPHT_SERVE_TRACE_INCLUDE` as a
    /// JSON string array).
    TraceInclude,
    /// `[serve.trace] exclude` — ordered function patterns excluded from
    /// request traces (default: `[]`, env override:
    /// `RIPHT_SERVE_TRACE_EXCLUDE` as a JSON string array).
    TraceExclude,
    /// `[serve] write_timeout` — how long a connection write may stay stalled
    /// before being closed (default: unset, env override:
    /// `RIPHT_SERVE_WRITE_TIMEOUT`, such as `"30s"`).
    WriteTimeout,
}

/// The precedence layer that supplied a configuration setting.
///
/// For standard settings, layers override one another in this order from
/// lowest to highest priority:
/// `Default` < `File` (`ripht.toml`) < `Environment` (`RIPHT_*`) < `Cli` < `Builder`.
///
/// For `[php.ini]` directives, `Cli` (`-d NAME=VALUE`) takes precedence over
/// `Builder`, matching how `php -d` overrides INI settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigSource {
    /// Built-in default value.
    Default,
    /// Value read from `ripht.toml`.
    File,
    /// Value read from a `RIPHT_*` environment variable.
    Environment,
    /// Explicit command-line flag.
    Cli,
    /// Value passed from Rust code via [`ConfigBuilder::overrides`] or
    /// [`Config::with_php_ini`].
    Builder,
}

/// One-based line and column position of a key or value inside `ripht.toml`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceLocation {
    /// One-based line number in the TOML file.
    pub line: usize,
    /// One-based Unicode scalar column number on that line.
    pub column: usize,
}

/// Describes where a setting came from without storing its value.
///
/// Keeping values out of `ConfigSourceSite` makes it safe to print or log
/// provenance information without leaking sensitive settings. Formatting a
/// `ConfigSourceSite` with [`fmt::Display`] produces a short human-readable
/// label such as `"default"`, `"ripht.toml line 4"`, `"RIPHT_SERVE_WORKERS"`,
/// `"command line"`, or `"program"`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigSourceSite {
    /// The layer that supplied the setting.
    pub source: ConfigSource,
    /// Path to the `ripht.toml` file when `source` is [`ConfigSource::File`].
    pub file: Option<PathBuf>,
    /// Line and column inside `file`, when known.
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

    /// Where the value came from, as an error message says it.
    fn described(&self) -> String {
        match (self.source, &self.file, &self.variable) {
            (ConfigSource::File, Some(file), _) => place(file, self.location),
            (ConfigSource::Environment, _, Some(name)) => {
                format!("the environment variable {}", name.to_string_lossy())
            }
            (ConfigSource::Default, ..) => "Ripht's default".to_string(),
            (ConfigSource::Cli | ConfigSource::Builder, ..) => format!("the {self}"),
            (ConfigSource::File | ConfigSource::Environment, ..) => self.to_string(),
        }
    }
}

/// `file` and the position in it, for an error message.
fn place(file: &Path, location: Option<SourceLocation>) -> String {
    match location {
        Some(location) => format!("{} ({location})", file.display()),
        None => file.display().to_string(),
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
            ConfigSource::Builder => f.write_str("program"),
        }
    }
}

/// Tracks which layer supplied a setting's active value and every earlier
/// layer it replaced, oldest first.
///
/// Returned by [`Config::origin`] and by [`Config::php_ini`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigOrigin {
    /// The source of the effective setting.
    winner: ConfigSourceSite,
    /// Sources overridden by the winner or earlier layers.
    overridden: Vec<ConfigSourceSite>,
}

impl ConfigOrigin {
    /// Returns the layer that supplied the active value.
    pub fn winner(&self) -> &ConfigSourceSite {
        &self.winner
    }

    /// Returns every layer replaced by a higher-precedence layer, oldest first.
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

    fn is_default(&self) -> bool {
        self.origin.winner.source == ConfigSource::Default
    }

    fn replace(&mut self, value: T, site: ConfigSourceSite) {
        self.value = value;
        self.origin.replace(site);
    }
}

/// Explicit configuration overrides passed via [`ConfigBuilder::cli`] or
/// [`ConfigBuilder::overrides`].
///
/// Leave fields as `None` (or empty for `php_ini`) to inherit lower layers.
///
/// Its [`fmt::Debug`] implementation reports only whether each field was set,
/// never the raw values.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct ConfigOverrides {
    /// Public directory relative to the application root (for example, `public`).
    pub public_root: Option<PathBuf>,
    /// Front controller relative to the application root (for example,
    /// `public/index.php`).
    pub front_controller: Option<PathBuf>,
    /// Runtime build store directory (relative to the invocation directory
    /// unless absolute).
    pub build_store: Option<PathBuf>,
    /// IP address or `localhost`, with a port (for example, `"127.0.0.1:8747"`).
    pub address: Option<String>,
    /// Number of PHP worker processes (must be at least `1`).
    pub workers: Option<u32>,
    /// Ordered function patterns included in request traces.
    pub trace_include: Option<Vec<String>>,
    /// Ordered function patterns excluded from request traces.
    pub trace_exclude: Option<Vec<String>>,
    /// Maximum duration a connection write may remain stalled before closing
    /// (must be nonzero and a whole number of milliseconds).
    pub write_timeout: Option<Duration>,
    /// Startup PHP INI `(directive, value)` pairs. Later entries for the same
    /// directive replace earlier ones; CLI entries win over Rust builder entries.
    pub php_ini: Vec<(String, String)>,
}

impl fmt::Debug for ConfigOverrides {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigOverrides")
            .field("public_root", &self.public_root.is_some())
            .field("front_controller", &self.front_controller.is_some())
            .field("build_store", &self.build_store.is_some())
            .field("address", &self.address.is_some())
            .field("workers", &self.workers.is_some())
            .field("trace_include", &self.trace_include.is_some())
            .field("trace_exclude", &self.trace_exclude.is_some())
            .field("write_timeout", &self.write_timeout.is_some())
            .field("php_ini", &!self.php_ini.is_empty())
            .finish()
    }
}

/// An error returned while locating, parsing, validating, or serializing
/// `ripht.toml` configuration.
///
/// Every variant maps to a stable machine-readable code via
/// [`ConfigError::code`] and avoids embedding potentially sensitive setting
/// values in its error message.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The application root or invocation directory does not exist or is not a
    /// directory.
    #[error("the {kind} {} can't be opened: {reason}", path.display())]
    Directory {
        /// Whether the application root or invocation directory failed.
        kind: ConfigDirectory,
        /// The directory that can't be opened.
        path: PathBuf,
        /// The I/O error category.
        reason: io::ErrorKind,
    },
    /// A `ripht.toml` file could not be read from disk.
    #[error("{} can't be read: {reason}", file.display())]
    ReadFile {
        /// Path to the unreadable configuration file.
        file: PathBuf,
        /// The I/O error category.
        reason: io::ErrorKind,
    },
    /// `ripht.toml` contained a TOML syntax error.
    #[error("invalid TOML in {}", place(file, *location))]
    MalformedFile {
        /// Path to the malformed configuration file.
        file: PathBuf,
        /// Line and column where parsing failed, if available.
        location: Option<SourceLocation>,
    },
    /// `ripht.toml` contained an unrecognized section or key.
    ///
    /// Unknown keys are rejected rather than silently ignored so typos fail
    /// fast.
    #[error("unknown setting {name} in {}", place(file, *location))]
    UnknownKey {
        /// Path to the configuration file.
        file: PathBuf,
        /// Line and column of the unknown key, if available.
        location: Option<SourceLocation>,
        /// The unknown name with its section, such as `[serve] worker`.
        name: String,
    },
    /// A top-level section (`[app]`, `[php]`, `[build]`, `[serve]`) or
    /// nested table (`[serve.trace]`, `[php.ini]`) was not written as a TOML
    /// table.
    #[error("{name} in {} must be a table of settings", place(file, *location))]
    InvalidSection {
        /// Path to the configuration file.
        file: PathBuf,
        /// Line and column of the invalid section, if available.
        location: Option<SourceLocation>,
        /// The section, such as `[serve.trace]`.
        name: String,
    },
    /// A recognized setting had the wrong type or failed validation (for
    /// example, `workers = 0`, an invalid `write_timeout` duration, or a
    /// `public` path containing `..`).
    #[error("{key} from {} must be {}", site.described(), key.accepts())]
    InvalidValue {
        /// Which setting failed validation.
        key: ConfigKey,
        /// Where the invalid value came from, without exposing the value.
        site: ConfigSourceSite,
    },
    /// The same `RIPHT_*` environment variable appeared more than once in the
    /// iterator passed to [`ConfigBuilder::environment`].
    #[error("the environment variable {} is set more than once", variable.display())]
    DuplicateEnvironment {
        /// Which setting was duplicated.
        key: ConfigKey,
        /// The name of the environment variable.
        variable: OsString,
    },
    /// The selected front controller does not live inside the selected public
    /// directory.
    #[error(
        "{} from {} must be inside the public folder, {} from {}",
        ConfigKey::FrontController,
        front_controller.described(),
        ConfigKey::PublicRoot,
        public_root.described()
    )]
    FrontControllerOutsidePublic {
        /// Where the front controller setting came from, without exposing its value.
        front_controller: ConfigSourceSite,
        /// Where the public directory setting came from, without exposing its value.
        public_root: Box<ConfigSourceSite>,
    },
    /// A value under `[php.ini]` was written as a bare number, boolean, or
    /// other non-string TOML type instead of a quoted string.
    ///
    /// `quoted` suggests the corrected TOML entry (for example,
    /// `opcache.enable = "1"`).
    #[error("[php.ini] {directive} in {} must be in quotes: {quoted}", place(file, *location))]
    PhpIniNotString {
        /// Path to the configuration file.
        file: PathBuf,
        /// Line and column of the non-string value, if available.
        location: Option<SourceLocation>,
        /// Full INI directive name (including dotted segments).
        directive: String,
        /// Suggested entry with its value quoted as a TOML string. The value of
        /// a directive whose name marks a secret is written as `"..."`.
        quoted: String,
    },
}

impl ConfigError {
    /// Complete list of stable machine-readable codes returned by
    /// [`ConfigError::code`].
    pub const ALL_CODES: &[&'static str] = &[
        "config_directory_unavailable",
        "config_file_unreadable",
        "config_toml_invalid",
        "config_key_unknown",
        "config_section_invalid",
        "config_value_invalid",
        "config_environment_duplicate",
        "config_front_controller_outside_public",
        "config_php_ini_not_string",
    ];

    /// Returns a stable, snake_case diagnostic code for this error variant.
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
            Self::PhpIniNotString { .. } => "config_php_ini_not_string",
        }
    }
}

impl fmt::Display for ConfigKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::PublicRoot => "[app] public",
            Self::FrontController => "[app] front_controller",
            Self::BuildStore => "[build] store",
            Self::PhpBuild => "[php] build",
            Self::Address => "[serve] address",
            Self::Workers => "[serve] workers",
            Self::TraceInclude => "[serve.trace] include",
            Self::TraceExclude => "[serve.trace] exclude",
            Self::WriteTimeout => "[serve] write_timeout",
        })
    }
}

impl ConfigKey {
    /// What the setting takes, for the message about a value it refuses.
    fn accepts(self) -> &'static str {
        match self {
            Self::PublicRoot => r#"a folder inside the application, such as "public""#,
            Self::FrontController => {
                r#"a PHP file inside the application, such as "public/index.php""#
            }
            Self::BuildStore => "the path of a folder",
            Self::PhpBuild => {
                r#"the name of a PHP build; "builtin" is reserved for the PHP inside the program"#
            }
            Self::Address => {
                r#"an IP address or "localhost" with a port, such as "127.0.0.1:8747""#
            }
            Self::Workers => "a whole number, 1 or higher",
            Self::TraceInclude | Self::TraceExclude => {
                r#"a list of names in quotes, such as ["strlen"]"#
            }
            Self::WriteTimeout => {
                r#"a whole number, 1 or higher, with the unit ms, s, m or h, such as "30s""#
            }
        }
    }
}

impl fmt::Display for SourceLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "line {}, column {}", self.line, self.column)
    }
}

impl fmt::Display for ConfigDirectory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Application => "application root",
            Self::Invocation => "working directory",
        })
    }
}

/// Identifies which directory failed to resolve in [`ConfigError::Directory`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigDirectory {
    /// The application root directory passed to [`ConfigBuilder::new`].
    Application,
    /// The command invocation directory passed to [`ConfigBuilder::new`].
    Invocation,
}

/// Validated, immutable `ripht.toml` configuration for one PHP application,
/// together with source history for every setting.
///
/// `Config` holds Ripht's own serving and runtime settings—separate from
/// the `.env` variables your PHP code reads with `getenv()` (see
/// [`EnvVars`](crate::EnvVars)).
///
/// # Supported `ripht.toml` keys
///
/// | Key | Default | `RIPHT_*` env override | Purpose |
/// |---|---|---|---|
/// | `[app] public` | the first of `public`, `web`, `htdocs` and `www` that holds an `index.php`, or `public` | `RIPHT_APP_PUBLIC` | Directory HTTP requests are served from |
/// | `[app] front_controller` | `<public>/index.php` | `RIPHT_APP_FRONT_CONTROLLER` | PHP script answering non-file requests |
/// | `[php] build` | none | `RIPHT_PHP_BUILD` (via [`PhpSelection::resolve`]) | Pinned PHP build name or ID |
/// | `[php.ini]` | none | — | Startup PHP INI directives (all values must be TOML strings) |
/// | `[build] store` | none | `RIPHT_BUILD_STORE` | Directory holding project PHP runtime builds |
/// | `[serve] address` | `127.0.0.1:8747` | `RIPHT_SERVE_ADDRESS` | IP address and port to listen on; `localhost` is `127.0.0.1` |
/// | `[serve] workers` | `1` | `RIPHT_SERVE_WORKERS` | Number of PHP workers (must be >= 1) |
/// | `[serve] write_timeout` | unset | `RIPHT_SERVE_WRITE_TIMEOUT` | Stalled connection write timeout (for example, `"30s"`) |
/// | `[serve.trace] include` | `[]` | `RIPHT_SERVE_TRACE_INCLUDE` (JSON array) | Ordered function patterns included in request traces |
/// | `[serve.trace] exclude` | `[]` | `RIPHT_SERVE_TRACE_EXCLUDE` (JSON array) | Ordered function patterns excluded from request traces |
///
/// Unknown sections or keys in `ripht.toml` return [`ConfigError::UnknownKey`].
///
/// # `[php.ini]` rules
///
/// Every value under `[php.ini]` must be a TOML string—write
/// `memory_limit = "512M"` and `opcache.enable = "1"`, never bare numbers or
/// booleans. Dotted directive names work unquoted. Entries apply before PHP
/// starts (so startup-only directives like `opcache.*` and `disable_functions`
/// take effect) and override `php.ini`, `PHPRC`, and `PHP_INI_SCAN_DIR`.
/// Command-line `-d NAME=VALUE` entries ([`ConfigBuilder::cli`]) override both
/// `[php.ini]` and Rust entries ([`ConfigBuilder::overrides`] /
/// [`Config::with_php_ini`]).
///
/// # Precedence and provenance
///
/// Standard settings layer in order: built-in defaults < `ripht.toml` <
/// `RIPHT_*` environment variables < CLI flags < Rust overrides. Call
/// [`origin`](Self::origin) to see which layer won and which layers it
/// replaced. Its [`fmt::Debug`] output prints only provenance metadata, never
/// raw setting values.
///
/// # Examples
///
/// ```rust
/// use std::ffi::OsString;
/// use std::fs;
/// use std::path::Path;
/// use std::time::Duration;
/// use ripht_app::{ConfigBuilder, ConfigKey, ConfigSource};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = tempfile::tempdir()?;
/// fs::write(
///     dir.path().join("ripht.toml"),
///     r#"
/// [app]
/// public = "web"
///
/// [serve]
/// workers = 2
/// write_timeout = "30s"
///
/// [php.ini]
/// memory_limit = "512M"
/// opcache.enable = "1"
/// "#,
/// )?;
///
/// let config = ConfigBuilder::new(dir.path(), dir.path())
///     .environment([(OsString::from("RIPHT_SERVE_WORKERS"), OsString::from("4"))])
///     .build()?;
///
/// assert_eq!(config.public_root(), Path::new("web"));
/// assert_eq!(config.front_controller(), Path::new("web/index.php"));
/// assert_eq!(config.workers().get(), 4);
/// assert_eq!(config.write_timeout(), Some(Duration::from_secs(30)));
///
/// // Ask which layer won and what it replaced:
/// let workers_origin = config.origin(ConfigKey::Workers);
/// assert_eq!(workers_origin.winner().source, ConfigSource::Environment);
/// assert_eq!(workers_origin.winner().to_string(), "RIPHT_SERVE_WORKERS");
/// assert_eq!(workers_origin.overridden().len(), 2); // default, then ripht.toml
///
/// // Inspect startup [php.ini] directives:
/// let ini: Vec<(&str, &str)> = config.php_ini().map(|(k, v, _)| (k, v)).collect();
/// assert_eq!(ini, vec![("memory_limit", "512M"), ("opcache.enable", "1")]);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Config {
    app_root: PathBuf,
    config_file: Option<PathBuf>,
    public: Setting<PathBuf>,
    front_controller: Setting<PathBuf>,
    build_store: Setting<Option<PathBuf>>,
    php_build: Setting<Option<String>>,
    build_store_path: Option<PathBuf>,
    address: Setting<SocketAddr>,
    workers: Setting<NonZeroU32>,
    trace_include: Setting<Vec<String>>,
    trace_exclude: Setting<Vec<String>>,
    write_timeout: Setting<Option<Duration>>,
    php_ini: Vec<(String, Setting<String>)>,
    unknown_variables: Vec<OsString>,
}

impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Config")
            .field("public", &self.public.origin)
            .field("front_controller", &self.front_controller.origin)
            .field("runtime_store", &self.build_store.origin)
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

impl Config {
    /// Loads `ripht.toml` for `path` (searching upward through parent
    /// directories up to the user's home directory) and applies any `RIPHT_*`
    /// variables from the current process environment.
    ///
    /// For deterministic tests or explicit CLI/Rust overrides, use
    /// [`Config::builder`] or [`ConfigBuilder::new`].
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] if `path` cannot be resolved, `ripht.toml` is
    /// unreadable or malformed, an unknown key is present, or any setting fails
    /// validation.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        Self::builder(path)
            .discover_ancestor_config(std::env::home_dir())
            .environment(std::env::vars_os())
            .build()
    }

    /// Starts a [`ConfigBuilder`] targeting `path`, using `"."` as the
    /// invocation directory.
    pub fn builder(path: impl Into<PathBuf>) -> ConfigBuilder {
        ConfigBuilder::new(path, ".")
    }

    /// Returns the canonicalized application root directory.
    pub fn app_root(&self) -> &Path {
        &self.app_root
    }

    /// Returns the path to the `ripht.toml` file that was loaded, or `None` if
    /// no file was found.
    pub fn config_file(&self) -> Option<&Path> {
        self.config_file.as_deref()
    }

    /// Returns the public web directory relative to [`app_root`](Self::app_root)
    /// (for example, `public`).
    pub fn public_root(&self) -> &Path {
        &self.public.value
    }

    /// Returns the PHP front controller path relative to
    /// [`app_root`](Self::app_root) (for example, `public/index.php`).
    pub fn front_controller(&self) -> &Path {
        &self.front_controller.value
    }

    /// Returns the resolved path to the runtime build store.
    ///
    /// If `[build] store` is relative, it is resolved against the directory
    /// containing the `ripht.toml` file that set it, or against the invocation
    /// directory otherwise.
    pub fn build_store(&self) -> Option<&Path> {
        self.build_store_path.as_deref()
    }

    /// Returns the address and port the HTTP server listens on (default:
    /// `127.0.0.1:8747`).
    pub fn address(&self) -> SocketAddr {
        self.address.value
    }

    /// Returns the validated, nonzero PHP worker count (default: `1`).
    pub fn workers(&self) -> NonZeroU32 {
        self.workers.value
    }

    /// Returns the ordered function-name patterns included in request traces.
    pub fn trace_includes(&self) -> &[String] {
        &self.trace_include.value
    }

    /// Returns the ordered function-name patterns excluded from request traces.
    pub fn trace_excludes(&self) -> &[String] {
        &self.trace_exclude.value
    }

    /// Returns how long a connection's pending write may stay stalled before
    /// the server closes it, or `None` when no timeout is configured.
    pub fn write_timeout(&self) -> Option<Duration> {
        self.write_timeout.value
    }

    /// Iterates over startup PHP INI entries as `(directive, value, origin)`,
    /// in the order each directive was first introduced.
    ///
    /// PHP applies these directives before startup—after `php.ini`, `PHPRC`,
    /// and `PHP_INI_SCAN_DIR`—so startup-only directives like `opcache.*` and
    /// `disable_functions` take effect and override external INI files.
    ///
    /// Precedence for the same directive is:
    /// `[php.ini]` in `ripht.toml` < Rust overrides ([`ConfigBuilder::overrides`]
    /// or [`with_php_ini`](Self::with_php_ini)) < CLI `-d NAME=VALUE`
    /// ([`ConfigBuilder::cli`]).
    pub fn php_ini(&self) -> impl Iterator<Item = (&str, &str, &ConfigOrigin)> {
        self.php_ini
            .iter()
            .map(|(name, setting)| (name.as_str(), setting.value.as_str(), &setting.origin))
    }

    /// Sets a startup PHP INI directive as a Rust override
    /// ([`ConfigSource::Builder`]).
    ///
    /// Replaces any `[php.ini]` or earlier Rust entry for `name`. If `name`
    /// was already set by [`ConfigBuilder::cli`], the CLI value keeps winning
    /// and this override is recorded in its [`ConfigOrigin::overridden`] list.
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

    /// Returns the names of the environment variables that start like a setting
    /// (`RIPHT_APP_`, `RIPHT_PHP_` or `RIPHT_SERVE_`) and that Ripht doesn't read,
    /// such as a misspelled `RIPHT_SERVE_WORKER`.
    ///
    /// They change nothing, so a program that reads the process environment
    /// prints a warning for each one.
    pub fn unknown_variables(&self) -> &[OsString] {
        &self.unknown_variables
    }

    /// Returns the winning source and overridden-layer history for `key`.
    pub fn origin(&self, key: ConfigKey) -> &ConfigOrigin {
        match key {
            ConfigKey::PublicRoot => &self.public.origin,
            ConfigKey::FrontController => &self.front_controller.origin,
            ConfigKey::BuildStore => &self.build_store.origin,
            ConfigKey::PhpBuild => &self.php_build.origin,
            ConfigKey::Address => &self.address.origin,
            ConfigKey::Workers => &self.workers.origin,
            ConfigKey::TraceInclude => &self.trace_include.origin,
            ConfigKey::TraceExclude => &self.trace_exclude.origin,
            ConfigKey::WriteTimeout => &self.write_timeout.origin,
        }
    }
}

/// Assembles a [`Config`] from defaults, `ripht.toml`, `RIPHT_*`
/// environment variables, CLI flags, and Rust overrides.
///
/// Nothing touches the process environment unless you pass
/// `std::env::vars_os()` to [`environment`](Self::environment), making
/// configuration resolution deterministic and easy to test.
///
/// # Examples
///
/// ```rust
/// use ripht_app::{ConfigBuilder, ConfigKey, ConfigOverrides, ConfigSource};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = tempfile::tempdir()?;
/// let mut overrides = ConfigOverrides::default();
/// overrides.address = Some(String::from("0.0.0.0:9000"));
/// overrides.workers = Some(8);
///
/// let config = ConfigBuilder::new(dir.path(), dir.path())
///     .overrides(overrides)
///     .build()?;
///
/// assert_eq!(config.address().to_string(), "0.0.0.0:9000");
/// assert_eq!(config.workers().get(), 8);
/// assert_eq!(config.origin(ConfigKey::Address).winner().source, ConfigSource::Builder);
/// assert_eq!(config.origin(ConfigKey::PublicRoot).winner().source, ConfigSource::Default);
/// # Ok(())
/// # }
/// ```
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
    /// Creates a builder for the application at `app_root` invoked from
    /// `invocation_dir`.
    ///
    /// Relative `app_root`, `config_file`, and `runtime_store` paths are
    /// resolved against `invocation_dir`.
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

    /// Selects an explicit `ripht.toml` path (resolved relative to
    /// `invocation_dir` when relative).
    ///
    /// When `Some(path)` is supplied, the file must exist and be readable.
    /// Pass `None` (the default) to look for an optional `ripht.toml` in the
    /// application root (and optionally ancestor directories via
    /// [`discover_ancestor_config`](Self::discover_ancestor_config)).
    pub fn config_file(mut self, path: Option<PathBuf>) -> Self {
        self.config_file = path;
        self
    }

    /// Walks up parent directories looking for `ripht.toml`, stopping at
    /// `home` when the application root lies inside `home`.
    ///
    /// If `home` is `None` or the application root is outside `home`, only
    /// `<app_root>/ripht.toml` is checked. Ignored when an explicit
    /// [`config_file`](Self::config_file) is set.
    pub fn discover_ancestor_config(mut self, home: Option<PathBuf>) -> Self {
        self.config_search_home = home;
        self
    }

    /// Supplies environment `(name, value)` pairs to read `RIPHT_*` overrides
    /// from (such as `std::env::vars_os()` or a synthetic list in tests).
    ///
    /// Non-`RIPHT_*` variables are ignored. Passing the same `RIPHT_*` key
    /// twice returns [`ConfigError::DuplicateEnvironment`].
    pub fn environment(mut self, values: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        self.environment = values.into_iter().collect();
        self
    }

    /// Supplies overrides parsed from command-line flags.
    ///
    /// Standard settings in `cli` override `ripht.toml` and `RIPHT_*`
    /// environment variables, and are themselves overridden by
    /// [`overrides`](Self::overrides). `cli.php_ini` entries (corresponding to
    /// `-d NAME=VALUE`) override both `ripht.toml` and Rust builder entries, and
    /// PHP reads their values as it reads those of `php -d`.
    pub fn cli(mut self, overrides: ConfigOverrides) -> Self {
        self.cli = overrides;
        self
    }

    /// Supplies programmatic Rust overrides.
    ///
    /// Highest-precedence layer for all settings except `php_ini`, where
    /// [`cli`](Self::cli) takes precedence.
    pub fn overrides(mut self, overrides: ConfigOverrides) -> Self {
        self.builder = overrides;
        self
    }

    /// Resolves and validates every layer, returning an immutable
    /// [`Config`].
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] if any directory cannot be resolved, a
    /// configuration file is unreadable or invalid, an unknown key appears, or
    /// any setting fails validation (including a front controller outside the
    /// public directory).
    pub fn build(self) -> Result<Config, ConfigError> {
        self.build_config(false)
    }

    /// Resolves only `[php] build` and `[build] store` (plus
    /// `RIPHT_BUILD_STORE` and `runtime_store` overrides), skipping web
    /// serving settings and `[php.ini]`.
    ///
    /// Used by CLI script runners (`ripht run` / `php`) that need to select a
    /// PHP build without inheriting web server or `[php.ini]` settings.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] if directories cannot be resolved or the
    /// `[php]` / `[build]` sections are invalid.
    pub fn build_php_selection(mut self) -> Result<Config, ConfigError> {
        self.environment
            .retain(|(key, _)| environment_key(key) == Some(ConfigKey::BuildStore));
        self.cli = ConfigOverrides {
            build_store: self.cli.build_store,
            ..ConfigOverrides::default()
        };
        self.builder = ConfigOverrides {
            build_store: self.builder.build_store,
            ..ConfigOverrides::default()
        };
        self.build_config(true)
    }

    fn build_config(mut self, php_selection_only: bool) -> Result<Config, ConfigError> {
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
            settings.ensure_valid_paths()?;
        }

        let unknown_variables = self
            .environment
            .iter()
            .map(|(name, _)| name)
            .filter(|name| is_unknown_variable(name))
            .cloned()
            .collect();
        settings.apply_environment(self.environment)?;
        let cli_php_ini = std::mem::take(&mut self.cli.php_ini);
        settings.apply_overrides(self.cli, ConfigSource::Cli)?;
        settings.apply_overrides(self.builder, ConfigSource::Builder)?;
        // `-d` wins over Rust entries, as php-cli puts it over php.ini.
        settings.apply_php_ini(cli_php_ini, ConfigSource::Cli);
        settings.ensure_valid_paths()?;

        if !php_selection_only
            && settings.public.is_default()
            && settings.front_controller.is_default()
            && let Some(web) = discover_from_root(&app_root, &EntrypointPolicy::default()).web()
        {
            settings.public.value = web.public_root().declared().to_path_buf();
            settings.front_controller.value =
                normalized_relative_path(web.front_controller().declared());
        }

        let build_store_path = settings.build_store.value.as_ref().map(|value| {
            if value.is_absolute() {
                value.clone()
            } else {
                let base = settings
                    .build_store
                    .origin
                    .winner
                    .file
                    .as_ref()
                    .and_then(|file| file.parent())
                    .unwrap_or(&invocation_dir);
                base.join(value)
            }
        });

        Ok(Config {
            app_root,
            config_file: path,
            public: settings.public,
            front_controller: settings.front_controller,
            build_store: settings.build_store,
            php_build: settings.php_build,
            build_store_path,
            address: settings.address,
            workers: settings.workers,
            trace_include: settings.trace_include,
            trace_exclude: settings.trace_exclude,
            write_timeout: settings.write_timeout,
            php_ini: settings.php_ini,
            unknown_variables,
        })
    }
}

struct Settings {
    public: Setting<PathBuf>,
    front_controller: Setting<PathBuf>,
    build_store: Setting<Option<PathBuf>>,
    php_build: Setting<Option<String>>,
    address: Setting<SocketAddr>,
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
            build_store: Setting::new(None),
            php_build: Setting::new(None),
            address: Setting::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 8747))),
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
                FileValue::BuildStore(value) => self.set_build_store(value, site)?,
                FileValue::PhpBuild(value) => self.php_build.replace(Some(value), site),
                FileValue::Address(value) => self.set_address(&value, site)?,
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
                return Err(ConfigError::DuplicateEnvironment {
                    key,
                    variable: name,
                });
            }

            let site = ConfigSourceSite::environment(name);
            match key {
                ConfigKey::PublicRoot => self.set_public(PathBuf::from(value), site)?,
                ConfigKey::FrontController => {
                    self.set_front_controller(PathBuf::from(value), site)?
                }
                ConfigKey::BuildStore => self.set_build_store(PathBuf::from(value), site)?,
                ConfigKey::PhpBuild => unreachable!("PHP selection resolves its own override"),
                ConfigKey::Address => {
                    self.set_address(&os_string(value, ConfigKey::Address, &site)?, site)?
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
        let site = ConfigSourceSite::new(source);
        if let Some(value) = overrides.public_root {
            self.set_public(value, site.clone())?;
        }
        if let Some(value) = overrides.front_controller {
            self.set_front_controller(value, site.clone())?;
        }
        if let Some(value) = overrides.build_store {
            self.set_build_store(value, site.clone())?;
        }
        if let Some(value) = overrides.address {
            self.set_address(&value, site.clone())?;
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
        if !is_valid_relative_path(&value) {
            return Err(invalid(ConfigKey::PublicRoot, &site));
        }
        let value = normalized_relative_path(&value);
        if self.front_controller.is_default() {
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
        if !is_valid_script_path(&value) {
            return Err(invalid(ConfigKey::FrontController, &site));
        }
        self.front_controller
            .replace(normalized_relative_path(&value), site);
        Ok(())
    }

    fn set_build_store(
        &mut self,
        value: PathBuf,
        site: ConfigSourceSite,
    ) -> Result<(), ConfigError> {
        if value.as_os_str().is_empty() || value.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(invalid(ConfigKey::BuildStore, &site));
        }
        self.build_store.replace(Some(value), site);
        Ok(())
    }

    fn set_address(&mut self, value: &str, site: ConfigSourceSite) -> Result<(), ConfigError> {
        let address = parse_address(value).ok_or_else(|| invalid(ConfigKey::Address, &site))?;
        self.address.replace(address, site);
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
        if !is_valid_trace_patterns(&value) {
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
        if !is_valid_trace_patterns(&value) {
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

    fn ensure_valid_paths(&self) -> Result<(), ConfigError> {
        let script = if self.public.value == Path::new(".") {
            Some(self.front_controller.value.as_path())
        } else {
            self.front_controller
                .value
                .strip_prefix(&self.public.value)
                .ok()
        };
        if !script.is_some_and(is_valid_script_path) {
            return Err(ConfigError::FrontControllerOutsidePublic {
                front_controller: self.front_controller.origin.winner.clone(),
                public_root: Box::new(self.public.origin.winner.clone()),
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
        if php_selection_only && !matches!(section, "php" | "build") {
            continue;
        }
        if !matches!(section, "app" | "php" | "build" | "serve") {
            return Err(ConfigError::UnknownKey {
                file: path.to_path_buf(),
                location: key_location(document.as_table(), section, contents),
                name: format!("[{section}]"),
            });
        }
        let table = item
            .as_table_like()
            .ok_or_else(|| ConfigError::InvalidSection {
                file: path.to_path_buf(),
                location: item.span().map(|span| locate(contents, span.start)),
                name: format!("[{section}]"),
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
    table: &dyn TableLike,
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
            let trace = item
                .as_table_like()
                .ok_or_else(|| ConfigError::InvalidSection {
                    file: path.to_path_buf(),
                    location,
                    name: "[serve.trace]".to_string(),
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
                    name: "[php.ini]".to_string(),
                })?;
            if !php_selection_only {
                parse_php_ini_table(ini, &[], contents, path, settings)?;
            }
            continue;
        }

        let key = match (section, name) {
            ("app", "public") => ConfigKey::PublicRoot,
            ("app", "front_controller") => ConfigKey::FrontController,
            ("build", "store") => ConfigKey::BuildStore,
            ("php", "build") => ConfigKey::PhpBuild,
            ("serve", "address") => ConfigKey::Address,
            ("serve", "workers") => ConfigKey::Workers,
            ("serve", "write_timeout") => ConfigKey::WriteTimeout,
            _ => {
                return Err(ConfigError::UnknownKey {
                    file: path.to_path_buf(),
                    location: key_location(table, name, contents),
                    name: format!("[{section}] {name}"),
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
    table: &dyn TableLike,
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
                    name: format!("[serve.trace] {name}"),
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
            let written = if Redactor::default().is_sensitive_key(&directive) {
                "...".to_string()
            } else {
                item.as_value().map_or_else(
                    || item.to_string(),
                    |value| value.clone().decorated("", "").to_string(),
                )
            };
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

fn key_location(table: &dyn TableLike, key: &str, contents: &str) -> Option<SourceLocation> {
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
        "RIPHT_BUILD_STORE" => Some(ConfigKey::BuildStore),
        "RIPHT_SERVE_ADDRESS" => Some(ConfigKey::Address),
        "RIPHT_SERVE_WORKERS" => Some(ConfigKey::Workers),
        "RIPHT_SERVE_TRACE_INCLUDE" => Some(ConfigKey::TraceInclude),
        "RIPHT_SERVE_TRACE_EXCLUDE" => Some(ConfigKey::TraceExclude),
        "RIPHT_SERVE_WRITE_TIMEOUT" => Some(ConfigKey::WriteTimeout),
        _ => None,
    }
}

/// Variables with a setting's prefix that Ripht reads outside [`Config`]: the
/// PHP build selection, the build scripts and the app server's workers.
const OTHER_VARIABLES: [&str; 6] = [
    "RIPHT_APP_SERVER_WORKER",
    "RIPHT_PHP_BUILD",
    "RIPHT_PHP_PROJECT",
    "RIPHT_PHP_SAPI_LINK_OWNER",
    "RIPHT_PHP_SAPI_PREFIX",
    "RIPHT_PHP_VERSION",
];

fn is_unknown_variable(name: &OsStr) -> bool {
    let text = name.to_string_lossy();

    ["RIPHT_APP_", "RIPHT_PHP_", "RIPHT_SERVE_"]
        .iter()
        .any(|prefix| text.starts_with(prefix))
        && environment_key(name).is_none()
        && !OTHER_VARIABLES.contains(&text.as_ref())
}

fn environment_patterns(
    value: OsString,
    key: ConfigKey,
    source: &ConfigSourceSite,
) -> Result<Vec<String>, ConfigError> {
    let value = os_string(value, key, source)?;
    serde_json::from_str(&value).map_err(|_| invalid(key, source))
}

/// Parses a `ripht.toml` duration string into a [`Duration`].
///
/// Accepts a non-negative integer immediately followed by `ms`, `s`, `m`, or
/// `h` (for example, `"250ms"`, `"30s"`, `"5m"`, or `"1h"`). Returns `None`
/// for unrecognized units, whitespace, negative numbers, or integer overflow.
///
/// # Examples
///
/// ```rust
/// use std::time::Duration;
/// use ripht_app::parse_duration;
///
/// assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
/// assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
/// assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
/// assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
/// assert_eq!(parse_duration("30"), None);
/// ```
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

fn is_valid_trace_patterns(patterns: &[String]) -> bool {
    patterns
        .iter()
        .all(|pattern| !pattern.is_empty() && !pattern.contains('\0'))
}

fn is_valid_relative_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    !bytes.contains(&0)
        && !bytes.contains(&b'\\')
        && !has_windows_drive_prefix(bytes)
        && !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

fn is_valid_script_path(path: &Path) -> bool {
    is_valid_relative_path(path)
        && path
            .components()
            .any(|component| matches!(component, Component::Normal(_)))
}

/// `path` without its `.` components, `/`-separated on every platform.
fn normalized_relative_path(path: &Path) -> PathBuf {
    let mut normalized = OsString::new();
    for component in path.components() {
        if let Component::Normal(name) = component {
            if !normalized.is_empty() {
                normalized.push("/");
            }
            normalized.push(name);
        }
    }

    if normalized.is_empty() {
        PathBuf::from(".")
    } else {
        normalized.into()
    }
}

/// Reads `localhost` as the IPv4 loopback address, so no name is looked up.
fn parse_address(value: &str) -> Option<SocketAddr> {
    match value.strip_prefix("localhost:") {
        Some(port) => format!("{}:{port}", Ipv4Addr::LOCALHOST).parse().ok(),
        None => value.parse().ok(),
    }
}

fn has_windows_drive_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn resolve_directory(path: &Path, kind: ConfigDirectory) -> Result<PathBuf, ConfigError> {
    let unavailable = |reason| ConfigError::Directory {
        kind,
        path: path.to_path_buf(),
        reason,
    };
    let directory = path
        .canonicalize()
        .map_err(|error| unavailable(error.kind()))?;
    if !directory.is_dir() {
        return Err(unavailable(io::ErrorKind::NotADirectory));
    }

    Ok(directory)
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
