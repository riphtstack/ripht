//! Typed `ripht.toml` configuration, `RIPHT_*` environment overrides, and
//! per-setting source history.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{IntErrorKind, NonZeroU32, NonZeroU128, NonZeroUsize};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use thiserror::Error;
use toml_edit::{Document, Item, Key, TableLike, Value};

use crate::entrypoint::discover_from_root;
use crate::{EntrypointPolicy, Redactor};

mod selection;

pub use selection::PhpSelection;

/// Largest `[serve] request_body_limit` and `response_buffer_limit` (128 MiB).
pub const MAX_BODY_BYTES: NonZeroUsize = NonZeroUsize::new(128 << 20).unwrap();

/// The longest time a setting takes, in hours.
const LONGEST_HOURS: u64 = 1_000_000;

/// Identifies one setting managed by [`Config`].
///
/// Pass a `ConfigKey` to [`Config::origin`] to inspect which layer
/// supplied a setting's effective value and which layers it replaced.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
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
    /// `[build] store` — directory holding the project's PHP builds
    /// (default: `$RIPHT_HOME/builds`, env override: `RIPHT_BUILD_STORE`).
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
    /// `[serve] request_timeout` — how long a PHP request may take, including
    /// time waiting for a worker, before the server ends it and replaces its
    /// worker (default: `30s`, env override: `RIPHT_SERVE_REQUEST_TIMEOUT`).
    RequestTimeout,
    /// `[serve] connection_idle_timeout` — how long a client connection may go
    /// without an active request before the server closes it (default: `75s`, env
    /// override: `RIPHT_SERVE_CONNECTION_IDLE_TIMEOUT`).
    ConnectionIdleTimeout,
    /// `[serve] write_timeout` — how long a client connection may read no response
    /// bytes before the server closes it (default: `60s`, env override:
    /// `RIPHT_SERVE_WRITE_TIMEOUT`).
    WriteTimeout,
    /// `[serve] max_connections` — client connections open at once (default:
    /// `1024`, plus one for each held stream the server allows; env override:
    /// `RIPHT_SERVE_MAX_CONNECTIONS`).
    MaxConnections,
    /// `[serve] request_body_limit` — largest request body, at most `128M`
    /// (default: `128M`, env override: `RIPHT_SERVE_REQUEST_BODY_LIMIT`).
    RequestBodyLimit,
    /// `[serve] request_body_budget` — bytes all request bodies share (default:
    /// four times the limit, env override: `RIPHT_SERVE_REQUEST_BODY_BUDGET`). A
    /// budget below the limit counts as the limit.
    RequestBodyBudget,
    /// `[serve] request_body_timeout` — how long the server waits for the next
    /// bytes of a request body (default: `60s`, env override:
    /// `RIPHT_SERVE_REQUEST_BODY_TIMEOUT`).
    RequestBodyTimeout,
    /// `[serve] response_buffer_limit` — largest buffered response, at most `128M`
    /// (default: `128M`, env override: `RIPHT_SERVE_RESPONSE_BUFFER_LIMIT`).
    ResponseBufferLimit,
    /// `[serve] response_buffer_budget` — bytes all buffered responses share
    /// (default: four times the limit, env override:
    /// `RIPHT_SERVE_RESPONSE_BUFFER_BUDGET`). A budget below the limit counts as the
    /// limit.
    ResponseBufferBudget,
    /// `[serve.trusted_proxies] networks` — addresses and networks of the reverse
    /// proxies whose forwarded headers are trusted (default: none, env override:
    /// `RIPHT_SERVE_TRUSTED_PROXIES_NETWORKS` as a JSON string array).
    TrustedProxyNetworks,
    /// `[serve.trusted_proxies] headers` — `X-Forwarded-*` headers those proxies
    /// set (default: none, env override: `RIPHT_SERVE_TRUSTED_PROXIES_HEADERS` as
    /// a JSON string array).
    TrustedProxyHeaders,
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
/// `"command line"`, or `"code"`.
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
    pub fn described(&self) -> String {
        match (self.source, &self.file, &self.variable) {
            (ConfigSource::File, Some(file), _) => place(file, self.location),
            (ConfigSource::Environment, _, Some(name)) => {
                format!("the environment variable {}", name.to_string_lossy())
            }
            (ConfigSource::Default, ..) => "Ripht's default".to_string(),
            (ConfigSource::Cli, ..) => "the command line".to_string(),
            (ConfigSource::File | ConfigSource::Environment | ConfigSource::Builder, ..) => {
                self.to_string()
            }
        }
    }
}

/// `file` and the position in it, for an error message.
fn place(file: &Path, location: Option<SourceLocation>) -> String {
    let file = dunce::simplified(file);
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
            ConfigSource::Builder => f.write_str("code"),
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

/// A `[php.ini]` entry's value and where it came from.
#[derive(Clone)]
struct IniValue {
    value: String,
    origin: ConfigOrigin,
}

/// The limits of `[serve]` on requests, client connections, request bodies and
/// buffered responses.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ServeLimits {
    /// How long a PHP request may take, including time waiting for a worker.
    /// `None`: 30 seconds.
    pub request_timeout: Option<Duration>,
    /// How long a client connection may go without an active request. `None`: 75
    /// seconds.
    pub connection_idle_timeout: Option<Duration>,
    /// How long a client connection may read no response bytes. `None`: 60
    /// seconds.
    pub write_timeout: Option<Duration>,
    /// Client connections open at once. `None`: 1,024, plus one for each held
    /// stream the server allows.
    pub max_connections: Option<NonZeroUsize>,
    /// Bytes of the largest request body, at most [`MAX_BODY_BYTES`]. `None`: 128
    /// MiB.
    pub request_body_limit: Option<NonZeroUsize>,
    /// Bytes all request bodies share, at least the largest body. `None`: four
    /// times the largest body.
    pub request_body_budget: Option<NonZeroUsize>,
    /// How long the server waits for the next bytes of a request body. `None`:
    /// 60 seconds.
    pub request_body_timeout: Option<Duration>,
    /// Bytes of the largest buffered response, at most [`MAX_BODY_BYTES`]. `None`:
    /// 128 MiB.
    pub response_buffer_limit: Option<NonZeroUsize>,
    /// Bytes all buffered responses share, at least the largest response. `None`:
    /// four times the largest response.
    pub response_buffer_budget: Option<NonZeroUsize>,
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
    /// Build store directory (relative to the invocation directory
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
    /// Limits on requests, connections, request bodies and buffered responses.
    /// Each duration must be nonzero and a whole number of milliseconds.
    pub limits: ServeLimits,
    /// Networks (`10.0.0.0/8`) and addresses of trusted reverse proxies.
    pub trusted_proxy_networks: Option<Vec<String>>,
    /// Headers those proxies set, such as `X-Forwarded-For`.
    pub trusted_proxy_headers: Option<Vec<String>>,
    /// Startup PHP INI `(directive, value)` pairs. Later entries for the same
    /// directive replace earlier ones; CLI entries win over Rust builder entries.
    pub php_ini: Vec<(String, String)>,
}

impl ConfigOverrides {
    /// Every setting but `php_ini`, with its value where one is set.
    fn written<'a>(&'a self) -> impl Iterator<Item = (ConfigKey, Written<'a>)> {
        let path = |path: &'a Option<PathBuf>| path.as_deref().map(Written::Path);
        let list = |list: &'a Option<Vec<String>>| list.as_deref().map(Written::List);
        let time = |time: Option<Duration>| time.map(Written::Duration);
        let count = |count: Option<NonZeroUsize>| count.map(|count| Written::Number(count.get()));
        let limits = &self.limits;

        [
            (ConfigKey::PublicRoot, path(&self.public_root)),
            (ConfigKey::FrontController, path(&self.front_controller)),
            (ConfigKey::BuildStore, path(&self.build_store)),
            (
                ConfigKey::Address,
                self.address.as_deref().map(Written::Text),
            ),
            (
                ConfigKey::Workers,
                self.workers
                    .map(|workers| Written::Number(workers as usize)),
            ),
            (ConfigKey::TraceInclude, list(&self.trace_include)),
            (ConfigKey::TraceExclude, list(&self.trace_exclude)),
            (ConfigKey::RequestTimeout, time(limits.request_timeout)),
            (
                ConfigKey::ConnectionIdleTimeout,
                time(limits.connection_idle_timeout),
            ),
            (ConfigKey::WriteTimeout, time(limits.write_timeout)),
            (ConfigKey::MaxConnections, count(limits.max_connections)),
            (
                ConfigKey::RequestBodyLimit,
                count(limits.request_body_limit),
            ),
            (
                ConfigKey::RequestBodyBudget,
                count(limits.request_body_budget),
            ),
            (
                ConfigKey::RequestBodyTimeout,
                time(limits.request_body_timeout),
            ),
            (
                ConfigKey::ResponseBufferLimit,
                count(limits.response_buffer_limit),
            ),
            (
                ConfigKey::ResponseBufferBudget,
                count(limits.response_buffer_budget),
            ),
            (
                ConfigKey::TrustedProxyNetworks,
                list(&self.trusted_proxy_networks),
            ),
            (
                ConfigKey::TrustedProxyHeaders,
                list(&self.trusted_proxy_headers),
            ),
        ]
        .into_iter()
        .filter_map(|(key, written)| Some((key, written?)))
    }
}

impl fmt::Debug for ConfigOverrides {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set: Vec<_> = self.written().map(|(key, _)| key).collect();

        formatter
            .debug_struct("ConfigOverrides")
            .field("set", &set)
            .field("php_ini", &!self.php_ini.is_empty())
            .finish()
    }
}

/// An error returned while locating, parsing, or validating `ripht.toml`
/// configuration.
///
/// Every variant maps to a stable machine-readable code via
/// [`ConfigError::code`]. The message holds a refused value only where no one
/// keeps a secret, as in `[serve] workers`, and never a path, a PHP build's name
/// or a trace pattern.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The application root or invocation directory does not exist or is not a
    /// directory.
    #[error("the {kind} {} cannot be opened: {reason}", dunce::simplified(path).display())]
    Directory {
        /// Whether the application root or invocation directory failed.
        kind: ConfigDirectory,
        /// The directory that cannot be opened.
        path: PathBuf,
        /// The I/O error category.
        reason: io::ErrorKind,
    },
    /// A `ripht.toml` file could not be read from disk.
    #[error("{} cannot be read: {reason}", dunce::simplified(file).display())]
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
    /// nested table (`[serve.trace]`, `[serve.trusted_proxies]`, `[php.ini]`)
    /// was not written as a TOML table.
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
    #[error(
        "{key}{} from {} must be {expected}{}",
        entry.map_or_else(String::new, |entry| format!(" entry {entry}")),
        site.described(),
        value.as_ref().map_or_else(String::new, |value| format!(", not {value}"))
    )]
    InvalidValue {
        /// Which setting failed validation.
        key: ConfigKey,
        /// The entry of the setting's list that is refused, counted from one.
        /// `None` where the whole value is.
        entry: Option<usize>,
        /// Where the invalid value came from.
        site: Box<ConfigSourceSite>,
        /// What the value or the entry must be, such as `128M or less`.
        expected: Box<str>,
        /// The refused value or entry, on one line and cut where it is long.
        /// `None` for a setting whose value may be private.
        value: Option<Box<str>>,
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
        "{} from {} must be inside the public directory{}",
        ConfigKey::FrontController,
        front_controller.described(),
        if public_root.source == ConfigSource::Default {
            format!("; set {} to the directory that holds it", ConfigKey::PublicRoot)
        } else {
            format!(", {} from {}", ConfigKey::PublicRoot, public_root.described())
        }
    )]
    FrontControllerOutsidePublic {
        /// Where the front controller setting came from, without exposing its value.
        front_controller: ConfigSourceSite,
        /// Where the public directory setting came from, without exposing its value.
        public_root: Box<ConfigSourceSite>,
    },
    /// One of the two lists in `[serve.trusted_proxies]` is set and the other is
    /// not, so no proxy would be trusted.
    #[error("{set} from {} does nothing without {missing}", site.described())]
    TrustedProxiesIncomplete {
        /// The list that is set.
        set: ConfigKey,
        /// Where it came from.
        site: ConfigSourceSite,
        /// The list that no layer sets.
        missing: ConfigKey,
    },
    /// A value under `[php.ini]` was written as a bare number, boolean, or
    /// other non-string TOML type instead of a quoted string.
    ///
    /// `quoted` suggests the corrected TOML entry (for example,
    /// `opcache.enable = "1"`).
    #[error("[php.ini] {directive} in {} must be in quotes (write {quoted})", place(file, *location))]
    PhpIniNotString {
        /// Path to the configuration file.
        file: PathBuf,
        /// Line and column of the non-string value, if available.
        location: Option<SourceLocation>,
        /// Full INI directive name (including dotted segments).
        directive: String,
        /// Suggested entry with its value quoted as a TOML string. An array, and
        /// the value of a directive whose name marks a secret, is written as
        /// `"..."`.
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
        "config_trusted_proxies_incomplete",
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
            Self::TrustedProxiesIncomplete { .. } => "config_trusted_proxies_incomplete",
            Self::PhpIniNotString { .. } => "config_php_ini_not_string",
        }
    }
}

impl fmt::Display for ConfigKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (section, name) = self.parts();

        write!(formatter, "[{section}] {name}")
    }
}

impl ConfigKey {
    /// Every setting.
    const ALL: [Self; 19] = [
        Self::PublicRoot,
        Self::FrontController,
        Self::BuildStore,
        Self::PhpBuild,
        Self::Address,
        Self::Workers,
        Self::TraceInclude,
        Self::TraceExclude,
        Self::RequestTimeout,
        Self::ConnectionIdleTimeout,
        Self::WriteTimeout,
        Self::MaxConnections,
        Self::RequestBodyLimit,
        Self::RequestBodyBudget,
        Self::RequestBodyTimeout,
        Self::ResponseBufferLimit,
        Self::ResponseBufferBudget,
        Self::TrustedProxyNetworks,
        Self::TrustedProxyHeaders,
    ];

    /// The setting's section and name in `ripht.toml`, which also name its
    /// variable: `RIPHT_SERVE_WORKERS` is `[serve] workers`.
    fn parts(self) -> (&'static str, &'static str) {
        match self {
            Self::PublicRoot => ("app", "public"),
            Self::FrontController => ("app", "front_controller"),
            Self::BuildStore => ("build", "store"),
            Self::PhpBuild => ("php", "build"),
            Self::Address => ("serve", "address"),
            Self::Workers => ("serve", "workers"),
            Self::TraceInclude => ("serve.trace", "include"),
            Self::TraceExclude => ("serve.trace", "exclude"),
            Self::RequestTimeout => ("serve", "request_timeout"),
            Self::ConnectionIdleTimeout => ("serve", "connection_idle_timeout"),
            Self::WriteTimeout => ("serve", "write_timeout"),
            Self::MaxConnections => ("serve", "max_connections"),
            Self::RequestBodyLimit => ("serve", "request_body_limit"),
            Self::RequestBodyBudget => ("serve", "request_body_budget"),
            Self::RequestBodyTimeout => ("serve", "request_body_timeout"),
            Self::ResponseBufferLimit => ("serve", "response_buffer_limit"),
            Self::ResponseBufferBudget => ("serve", "response_buffer_budget"),
            Self::TrustedProxyNetworks => ("serve.trusted_proxies", "networks"),
            Self::TrustedProxyHeaders => ("serve.trusted_proxies", "headers"),
        }
    }

    fn in_file(section: &str, name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|key| key.parts() == (section, name))
    }

    fn of_variable(variable: &OsStr) -> Option<Self> {
        let variable = variable.to_str()?;

        Self::ALL.into_iter().find(|key| {
            let (section, name) = key.parts();

            format!("RIPHT_{section}_{name}")
                .replace('.', "_")
                .to_ascii_uppercase()
                == variable
        })
    }

    /// What the setting takes, for the message about a value it refuses.
    fn accepts(self) -> &'static str {
        match self {
            Self::PublicRoot => r#"a directory inside the application, such as "public""#,
            Self::FrontController => {
                r#"a PHP file inside the application, such as "public/index.php""#
            }
            Self::BuildStore => "a directory path",
            Self::PhpBuild => {
                r#"the name of a PHP build; "builtin" is reserved for the PHP built into this executable"#
            }
            Self::Address => {
                r#"an IP address or "localhost" with a port, such as "127.0.0.1:8747""#
            }
            Self::Workers | Self::MaxConnections => "a whole number, 1 or higher",
            Self::TraceInclude | Self::TraceExclude => {
                r#"a list of names in quotes, such as ["strlen"]"#
            }
            Self::RequestTimeout
            | Self::ConnectionIdleTimeout
            | Self::WriteTimeout
            | Self::RequestBodyTimeout => {
                r#"a whole number above zero with ms, s, m, or h, such as "30s""#
            }
            Self::RequestBodyLimit
            | Self::RequestBodyBudget
            | Self::ResponseBufferLimit
            | Self::ResponseBufferBudget => {
                r#"a whole number of bytes above zero, or with K, M, or G, such as "128M""#
            }
            Self::TrustedProxyNetworks => {
                r#"a list of IP addresses and networks in quotes, such as ["10.0.0.0/8", "::1"]"#
            }
            Self::TrustedProxyHeaders => {
                r#"a list of X-Forwarded-For, X-Forwarded-Host, X-Forwarded-Proto, and X-Forwarded-Port in quotes, such as ["X-Forwarded-For"]"#
            }
        }
    }

    /// Whether the message about a refused value may hold it. Names of files,
    /// PHP builds and functions may be private.
    fn shows_value(self) -> bool {
        match self {
            Self::PublicRoot
            | Self::FrontController
            | Self::BuildStore
            | Self::PhpBuild
            | Self::TraceInclude
            | Self::TraceExclude => false,
            Self::Address
            | Self::Workers
            | Self::RequestTimeout
            | Self::ConnectionIdleTimeout
            | Self::WriteTimeout
            | Self::MaxConnections
            | Self::RequestBodyLimit
            | Self::RequestBodyBudget
            | Self::RequestBodyTimeout
            | Self::ResponseBufferLimit
            | Self::ResponseBufferBudget
            | Self::TrustedProxyNetworks
            | Self::TrustedProxyHeaders => true,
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
/// | `[app] front_controller` | `<public>/index.php` | `RIPHT_APP_FRONT_CONTROLLER` | PHP script responding to non-file requests |
/// | `[php] build` | none | `RIPHT_PHP_BUILD` (via [`PhpSelection::resolve`]) | Pinned PHP build name or ID |
/// | `[php.ini]` | none | — | Startup PHP INI directives (all values must be TOML strings) |
/// | `[build] store` | `$RIPHT_HOME/builds` | `RIPHT_BUILD_STORE` | Directory holding the project's PHP builds |
/// | `[serve] address` | `127.0.0.1:8747` | `RIPHT_SERVE_ADDRESS` | IP address and port to listen on; `localhost` is `127.0.0.1` |
/// | `[serve] workers` | `1` | `RIPHT_SERVE_WORKERS` | Number of PHP workers (must be >= 1) |
/// | `[serve] request_timeout` | `30s` | `RIPHT_SERVE_REQUEST_TIMEOUT` | Ends a PHP request that takes longer, including time waiting for a worker, and replaces its worker |
/// | `[serve] connection_idle_timeout` | `75s` | `RIPHT_SERVE_CONNECTION_IDLE_TIMEOUT` | Closes a client connection that has no active request for this duration |
/// | `[serve] write_timeout` | `60s` | `RIPHT_SERVE_WRITE_TIMEOUT` | Closes a client connection that reads no response bytes for this duration |
/// | `[serve] max_connections` | `1024`, plus one for each held stream the server allows | `RIPHT_SERVE_MAX_CONNECTIONS` | Client connections open at once |
/// | `[serve] request_body_limit` | `128M` | `RIPHT_SERVE_REQUEST_BODY_LIMIT` | Largest request body, at most `128M` |
/// | `[serve] request_body_budget` | four times the limit | `RIPHT_SERVE_REQUEST_BODY_BUDGET` | Bytes all request bodies share; if below the limit, the limit is used |
/// | `[serve] request_body_timeout` | `60s` | `RIPHT_SERVE_REQUEST_BODY_TIMEOUT` | How long the server waits for the next bytes of a request body |
/// | `[serve] response_buffer_limit` | `128M` | `RIPHT_SERVE_RESPONSE_BUFFER_LIMIT` | Largest buffered response, at most `128M` |
/// | `[serve] response_buffer_budget` | four times the limit | `RIPHT_SERVE_RESPONSE_BUFFER_BUDGET` | Bytes all buffered responses share; if below the limit, the limit is used |
/// | `[serve.trace] include` | `[]` | `RIPHT_SERVE_TRACE_INCLUDE` (JSON array) | Ordered function patterns included in request traces |
/// | `[serve.trace] exclude` | `[]` | `RIPHT_SERVE_TRACE_EXCLUDE` (JSON array) | Ordered function patterns excluded from request traces |
/// | `[serve.trusted_proxies] networks` | none | `RIPHT_SERVE_TRUSTED_PROXIES_NETWORKS` (JSON array) | Addresses and networks of the reverse proxies whose forwarded headers are trusted |
/// | `[serve.trusted_proxies] headers` | none | `RIPHT_SERVE_TRUSTED_PROXIES_HEADERS` (JSON array) | `X-Forwarded-*` headers those proxies set |
///
/// A size is a number of bytes, or a string with `K`, `M` or `G` as in `php.ini`
/// (`"128M"`). A duration is a string with `ms`, `s`, `m` or `h` (`"30s"`).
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
/// assert_eq!(config.limits().write_timeout, Some(Duration::from_secs(30)));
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
    settings: Settings,
    build_store_path: Option<PathBuf>,
    unknown_variables: Vec<OsString>,
}

impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Config")
            .field("origins", &self.settings.origins)
            .field(
                "php_ini",
                &self
                    .settings
                    .php_ini
                    .iter()
                    .map(|(name, entry)| (name, &entry.origin))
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
        &self.settings.public
    }

    /// Returns the PHP front controller path relative to
    /// [`app_root`](Self::app_root) (for example, `public/index.php`).
    pub fn front_controller(&self) -> &Path {
        &self.settings.front_controller
    }

    /// Returns the resolved path to the build store, or `None` when no layer
    /// sets it and `ripht` uses `$RIPHT_HOME/builds`.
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
        self.settings.address
    }

    /// Returns the validated, nonzero PHP worker count (default: `1`).
    pub fn workers(&self) -> NonZeroU32 {
        self.settings.workers
    }

    /// Returns the ordered function-name patterns included in request traces.
    pub fn trace_includes(&self) -> &[String] {
        &self.settings.trace_include
    }

    /// Returns the ordered function-name patterns excluded from request traces.
    pub fn trace_excludes(&self) -> &[String] {
        &self.settings.trace_exclude
    }

    /// Returns the limits on connections, request bodies and buffered responses.
    pub fn limits(&self) -> &ServeLimits {
        &self.settings.limits
    }

    /// Returns the address and prefix length of each trusted reverse proxy's
    /// network. A single address has the longest prefix.
    pub fn trusted_proxy_networks(&self) -> &[(IpAddr, u8)] {
        &self.settings.trusted_proxy_networks
    }

    /// Returns the headers trusted reverse proxies set, in lowercase.
    pub fn trusted_proxy_headers(&self) -> &[&'static str] {
        &self.settings.trusted_proxy_headers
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
        self.settings
            .php_ini
            .iter()
            .map(|(name, entry)| (name.as_str(), entry.value.as_str(), &entry.origin))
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
        let entries = &mut self.settings.php_ini;
        match entries.iter_mut().find(|(known, _)| *known == name) {
            Some((_, entry)) if entry.origin.winner.source == ConfigSource::Cli => {
                entry.origin.overridden.push(site);
            }
            _ => set_php_ini(entries, name, value.into(), site),
        }
        self
    }

    /// Returns the names of the environment variables that start like a setting
    /// (`RIPHT_APP_`, `RIPHT_PHP_` or `RIPHT_SERVE_`) and that Ripht does not read,
    /// such as a misspelled `RIPHT_SERVE_WORKER`.
    ///
    /// They change nothing, so a program that reads the process environment
    /// prints a warning for each one.
    pub fn unknown_variables(&self) -> &[OsString] {
        &self.unknown_variables
    }

    /// Returns the winning source and overridden-layer history for `key`.
    pub fn origin(&self, key: ConfigKey) -> &ConfigOrigin {
        &self.settings.origins[&key]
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
    /// Relative `app_root`, `config_file`, and `build_store` paths are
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
    /// `RIPHT_BUILD_STORE` and `build_store` overrides), skipping web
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
            .retain(|(name, _)| ConfigKey::of_variable(name) == Some(ConfigKey::BuildStore));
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
            settings.apply_file(&contents, path, php_selection_only)?;
            // A path the file leaves out can still come from a variable, a flag or code.
            if !settings.is_default(ConfigKey::PublicRoot)
                && !settings.is_default(ConfigKey::FrontController)
            {
                settings.ensure_valid_paths()?;
            }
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

        if !php_selection_only
            && settings.is_default(ConfigKey::PublicRoot)
            && let Some(web) = discover_from_root(&app_root, &EntrypointPolicy::default()).web()
        {
            settings.public = web.public_root().declared().to_path_buf();
            if settings.is_default(ConfigKey::FrontController) {
                settings.front_controller =
                    normalized_relative_path(web.front_controller().declared());
            }
        }
        settings.ensure_valid_paths()?;
        settings.ensure_complete_proxies()?;

        let build_store_path = settings.build_store.as_ref().map(|value| {
            if value.is_absolute() {
                value.clone()
            } else {
                let base = settings.origins[&ConfigKey::BuildStore]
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
            settings,
            build_store_path,
            unknown_variables,
        })
    }
}

/// The value of every setting and where each came from.
#[derive(Clone)]
struct Settings {
    public: PathBuf,
    front_controller: PathBuf,
    build_store: Option<PathBuf>,
    php_build: Option<String>,
    address: SocketAddr,
    workers: NonZeroU32,
    trace_include: Vec<String>,
    trace_exclude: Vec<String>,
    limits: ServeLimits,
    trusted_proxy_networks: Vec<(IpAddr, u8)>,
    trusted_proxy_headers: Vec<&'static str>,
    origins: BTreeMap<ConfigKey, ConfigOrigin>,
    php_ini: Vec<(String, IniValue)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            public: PathBuf::from("public"),
            front_controller: PathBuf::from("public/index.php"),
            build_store: None,
            php_build: None,
            address: SocketAddr::from((Ipv4Addr::LOCALHOST, 8747)),
            workers: NonZeroU32::MIN,
            trace_include: Vec::new(),
            trace_exclude: Vec::new(),
            limits: ServeLimits::default(),
            trusted_proxy_networks: Vec::new(),
            trusted_proxy_headers: Vec::new(),
            origins: ConfigKey::ALL
                .map(|key| (key, ConfigOrigin::default()))
                .into(),
            php_ini: Vec::new(),
        }
    }
}

impl Settings {
    fn is_default(&self, key: ConfigKey) -> bool {
        self.origins[&key].winner.source == ConfigSource::Default
    }

    /// Gives `key` the value that `site` holds.
    fn set(
        &mut self,
        key: ConfigKey,
        written: Written<'_>,
        site: ConfigSourceSite,
    ) -> Result<(), ConfigError> {
        self.read(key, written)
            .map_err(|refused| refused.of(key, written, &site))?;
        self.origins
            .get_mut(&key)
            .expect("every setting has an origin")
            .replace(site);

        Ok(())
    }

    fn read(&mut self, key: ConfigKey, written: Written<'_>) -> Result<(), Refused> {
        match key {
            ConfigKey::PublicRoot => {
                let public = written
                    .path()
                    .filter(|path| is_valid_relative_path(path))
                    .ok_or(Refused::Value)?;
                if self.is_default(ConfigKey::FrontController) {
                    self.front_controller = normalized_relative_path(&public.join("index.php"));
                }
                self.public = normalized_relative_path(public);
            }
            ConfigKey::FrontController => {
                self.front_controller = written
                    .path()
                    .filter(|path| is_valid_script_path(path))
                    .map(normalized_relative_path)
                    .ok_or(Refused::Value)?;
            }
            ConfigKey::BuildStore => {
                let store = written
                    .path()
                    .filter(|path| is_valid_store_path(path))
                    .ok_or(Refused::Value)?;
                self.build_store = Some(store.to_owned());
            }
            ConfigKey::PhpBuild => {
                let build = written
                    .text()
                    .filter(|build| !build.trim().is_empty() && *build != "builtin")
                    .ok_or(Refused::Value)?;
                self.php_build = Some(build.to_owned());
            }
            ConfigKey::Address => {
                self.address = written
                    .text()
                    .and_then(parse_address)
                    .ok_or(Refused::Value)?;
            }
            ConfigKey::Workers => self.workers = written.count(NonZeroU32::MAX)?,
            ConfigKey::TraceInclude => {
                self.trace_include = written.entries(trace_pattern, TRACE_PATTERN)?;
            }
            ConfigKey::TraceExclude => {
                self.trace_exclude = written.entries(trace_pattern, TRACE_PATTERN)?;
            }
            ConfigKey::RequestTimeout => self.limits.request_timeout = Some(written.duration()?),
            ConfigKey::ConnectionIdleTimeout => {
                self.limits.connection_idle_timeout = Some(written.duration()?);
            }
            ConfigKey::WriteTimeout => self.limits.write_timeout = Some(written.duration()?),
            ConfigKey::MaxConnections => {
                self.limits.max_connections = Some(written.count(NonZeroUsize::MAX)?);
            }
            ConfigKey::RequestBodyLimit => {
                self.limits.request_body_limit = Some(written.size(MAX_BODY_BYTES)?);
            }
            ConfigKey::RequestBodyBudget => {
                self.limits.request_body_budget = Some(written.size(NonZeroUsize::MAX)?);
            }
            ConfigKey::RequestBodyTimeout => {
                self.limits.request_body_timeout = Some(written.duration()?);
            }
            ConfigKey::ResponseBufferLimit => {
                self.limits.response_buffer_limit = Some(written.size(MAX_BODY_BYTES)?);
            }
            ConfigKey::ResponseBufferBudget => {
                self.limits.response_buffer_budget = Some(written.size(NonZeroUsize::MAX)?);
            }
            ConfigKey::TrustedProxyNetworks => {
                self.trusted_proxy_networks = written.entries(
                    parse_network,
                    r#"an IP address or network in quotes, such as "10.0.0.0/8""#,
                )?;
            }
            ConfigKey::TrustedProxyHeaders => {
                self.trusted_proxy_headers = written.entries(
                    forwarded_header,
                    "X-Forwarded-For, X-Forwarded-Host, X-Forwarded-Proto, or X-Forwarded-Port in quotes",
                )?;
            }
        }

        Ok(())
    }

    fn apply_file(
        &mut self,
        contents: &str,
        path: &Path,
        php_selection_only: bool,
    ) -> Result<(), ConfigError> {
        let document =
            Document::parse(contents.to_owned()).map_err(|error| ConfigError::MalformedFile {
                file: path.to_path_buf(),
                location: error.span().map(|span| locate(contents, span.start)),
            })?;
        for (section, item) in document.iter() {
            if php_selection_only && !matches!(section, "php" | "build") {
                continue;
            }
            // `["serve.trace"]` is one name in TOML, not a table in `[serve]`.
            if section.contains('.') || !is_section(section) {
                return Err(ConfigError::UnknownKey {
                    file: path.to_path_buf(),
                    location: key_location(document.as_table(), section, contents),
                    name: format!("[{section}]"),
                });
            }
            let location = item.span().map(|span| locate(contents, span.start));
            let table = section_table(section, item, path, location)?;
            self.apply_section(section, table, contents, path, php_selection_only)?;
        }

        Ok(())
    }

    fn apply_section(
        &mut self,
        section: &str,
        table: &dyn TableLike,
        contents: &str,
        path: &Path,
        php_selection_only: bool,
    ) -> Result<(), ConfigError> {
        for (name, item) in table.iter() {
            let location = item
                .span()
                .or_else(|| table.get_key_value(name).and_then(|(key, _)| key.span()))
                .map(|span| locate(contents, span.start));
            let nested = format!("{section}.{name}");
            if nested == "php.ini" {
                let ini = section_table(&nested, item, path, location)?;
                if !php_selection_only {
                    self.apply_php_ini_table(ini, &[], contents, path)?;
                }
                continue;
            }
            if is_section(&nested) {
                let table = section_table(&nested, item, path, location)?;
                self.apply_section(&nested, table, contents, path, php_selection_only)?;
                continue;
            }
            let key = ConfigKey::in_file(section, name).ok_or_else(|| ConfigError::UnknownKey {
                file: path.to_path_buf(),
                location: key_location(table, name, contents),
                name: format!("[{section}] {name}"),
            })?;
            self.set(
                key,
                Written::Item(item),
                ConfigSourceSite::file(path, location),
            )?;
        }

        Ok(())
    }

    /// Reads `[php.ini]`, naming a nested table's entries by their dotted path, as
    /// `opcache.enable = "1"` nests `enable` under `opcache` in TOML.
    fn apply_php_ini_table(
        &mut self,
        table: &dyn TableLike,
        parents: &[&str],
        contents: &str,
        path: &Path,
    ) -> Result<(), ConfigError> {
        for (name, item) in table.iter() {
            let segments = [parents, &[name]].concat();
            if let Some(nested) = item.as_table_like() {
                self.apply_php_ini_table(nested, &segments, contents, path)?;
                continue;
            }
            let location = item
                .span()
                .or_else(|| table.get_key_value(name).and_then(|(key, _)| key.span()))
                .map(|span| locate(contents, span.start));
            let directive = segments.join(".");
            let Some(value) = item.as_str() else {
                let written = match item.as_value() {
                    Some(value)
                        if !value.is_array()
                            && !Redactor::default().is_sensitive_key(&directive) =>
                    {
                        value.clone().decorated("", "").to_string()
                    }
                    _ => "...".to_string(),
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
            set_php_ini(
                &mut self.php_ini,
                directive,
                value.to_owned(),
                ConfigSourceSite::file(path, location),
            );
        }

        Ok(())
    }

    fn apply_environment(
        &mut self,
        environment: Vec<(OsString, OsString)>,
    ) -> Result<(), ConfigError> {
        let mut seen = HashSet::new();
        for (name, value) in environment {
            let Some(key) = ConfigKey::of_variable(&name) else {
                continue;
            };
            if !seen.insert(key) {
                return Err(ConfigError::DuplicateEnvironment {
                    key,
                    variable: name,
                });
            }
            // `PhpSelection::resolve` reads this variable.
            if key == ConfigKey::PhpBuild {
                continue;
            }
            self.set(
                key,
                Written::Variable(&value),
                ConfigSourceSite::environment(name),
            )?;
        }

        Ok(())
    }

    fn apply_overrides(
        &mut self,
        overrides: ConfigOverrides,
        source: ConfigSource,
    ) -> Result<(), ConfigError> {
        for (key, written) in overrides.written() {
            self.set(key, written, ConfigSourceSite::new(source))?;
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

    fn ensure_valid_paths(&self) -> Result<(), ConfigError> {
        let script = if self.public == Path::new(".") {
            Some(self.front_controller.as_path())
        } else {
            self.front_controller.strip_prefix(&self.public).ok()
        };
        if !script.is_some_and(is_valid_script_path) {
            let winner = |key| self.origins[&key].winner.clone();

            return Err(ConfigError::FrontControllerOutsidePublic {
                front_controller: winner(ConfigKey::FrontController),
                public_root: Box::new(winner(ConfigKey::PublicRoot)),
            });
        }

        Ok(())
    }

    /// Refuses one list of `[serve.trusted_proxies]` without the other. An empty
    /// list turns the proxies of a lower layer off.
    fn ensure_complete_proxies(&self) -> Result<(), ConfigError> {
        let networks = ConfigKey::TrustedProxyNetworks;
        let headers = ConfigKey::TrustedProxyHeaders;
        let (set, missing) = if !self.trusted_proxy_networks.is_empty() && self.is_default(headers)
        {
            (networks, headers)
        } else if !self.trusted_proxy_headers.is_empty() && self.is_default(networks) {
            (headers, networks)
        } else {
            return Ok(());
        };

        Err(ConfigError::TrustedProxiesIncomplete {
            set,
            site: self.origins[&set].winner.clone(),
            missing,
        })
    }
}

/// What an entry of a trace list must be.
const TRACE_PATTERN: &str = r#"a name in quotes, such as "strlen""#;

/// Why a setting refuses its value.
enum Refused {
    Value,
    /// The value is over the maximum. Holds what it must be.
    TooLarge(String),
    /// One entry of the list, counted from one.
    Entry {
        entry: usize,
        expected: &'static str,
        value: String,
    },
}

impl Refused {
    /// The error about the value of `key` that `site` holds.
    fn of(self, key: ConfigKey, written: Written<'_>, site: &ConfigSourceSite) -> ConfigError {
        let (entry, expected, value) = match self {
            Self::Value => (None, key.accepts().into(), written.to_string()),
            Self::TooLarge(expected) => (None, expected.into(), written.to_string()),
            Self::Entry {
                entry,
                expected,
                value,
            } => (Some(entry), expected.into(), value),
        };

        ConfigError::InvalidValue {
            key,
            entry,
            site: Box::new(site.clone()),
            expected,
            value: key.shows_value().then(|| value.into()),
        }
    }
}

impl From<ValueError> for Refused {
    fn from(error: ValueError) -> Self {
        match error {
            ValueError::Invalid(_) => Self::Value,
            ValueError::TooLarge(_) => Self::TooLarge(error.to_string()),
        }
    }
}

/// A setting's value as one layer holds it.
#[derive(Clone, Copy)]
enum Written<'a> {
    /// In `ripht.toml`.
    Item(&'a Item),
    /// In an environment variable.
    Variable(&'a OsStr),
    Text(&'a str),
    Path(&'a Path),
    Number(usize),
    Duration(Duration),
    List(&'a [String]),
}

impl<'a> Written<'a> {
    fn text(self) -> Option<&'a str> {
        match self {
            Self::Item(item) => item.as_str(),
            Self::Variable(value) => value.to_str(),
            Self::Text(text) => Some(text),
            Self::Path(_) | Self::Number(_) | Self::Duration(_) | Self::List(_) => None,
        }
    }

    fn path(self) -> Option<&'a Path> {
        match self {
            Self::Path(path) => Some(path),
            Self::Variable(value) => Some(Path::new(value)),
            _ => self.text().map(Path::new),
        }
    }

    fn count<N>(self, maximum: N) -> Result<N, Refused>
    where
        N: fmt::Display + PartialOrd + TryFrom<NonZeroU128>,
    {
        let digits = self.digits().ok_or(Refused::Value)?;

        Ok(parse_count(&digits, maximum)?)
    }

    fn size(self, maximum: NonZeroUsize) -> Result<NonZeroUsize, Refused> {
        let size = self
            .text()
            .map(ToOwned::to_owned)
            .or_else(|| self.digits())
            .ok_or(Refused::Value)?;

        Ok(parse_size(&size, maximum)?)
    }

    /// A number as text. In `ripht.toml` it has no quotes.
    fn digits(self) -> Option<String> {
        match self {
            Self::Item(item) => Some(item.as_integer()?.to_string()),
            Self::Number(number) => Some(number.to_string()),
            _ => Some(self.text()?.to_owned()),
        }
    }

    fn duration(self) -> Result<Duration, Refused> {
        let Self::Duration(duration) = self else {
            return Ok(parse_duration(self.text().ok_or(Refused::Value)?)?);
        };
        if duration.is_zero() || !duration.subsec_nanos().is_multiple_of(1_000_000) {
            return Err(Refused::Value);
        }

        Ok(no_longer_than_the_longest(duration)?)
    }

    /// The list with each entry read by `parse`, which takes what `expected` says.
    fn entries<T>(
        self,
        parse: impl Fn(&str) -> Option<T>,
        expected: &'static str,
    ) -> Result<Vec<T>, Refused> {
        let entries = self.list().ok_or(Refused::Value)?;

        (1..)
            .zip(entries)
            .map(|(entry, written)| {
                let refused = |value| Refused::Entry {
                    entry,
                    expected,
                    value,
                };
                let text = written.map_err(refused)?;

                parse(&text).ok_or_else(|| refused(Written::Text(&text).to_string()))
            })
            .collect()
    }

    /// The entries of a list. An entry that is not text is an `Err` with what a
    /// message shows of it.
    fn list(self) -> Option<Vec<Result<String, String>>> {
        match self {
            Self::Item(item) => Some(
                item.as_array()?
                    .iter()
                    .map(|entry| match entry.as_str() {
                        Some(text) => Ok(text.to_owned()),
                        None => Err(Written::Item(&entry.clone().into()).to_string()),
                    })
                    .collect(),
            ),
            Self::Variable(value) => {
                let entries: Vec<serde_json::Value> = serde_json::from_str(value.to_str()?).ok()?;

                Some(
                    entries
                        .into_iter()
                        .map(|entry| match entry {
                            serde_json::Value::String(text) => Ok(text),
                            serde_json::Value::Array(_) => Err("a list".to_owned()),
                            serde_json::Value::Object(_) => Err("a table".to_owned()),
                            entry => Err(entry.to_string()),
                        })
                        .collect(),
                )
            }
            Self::List(list) => Some(list.iter().cloned().map(Ok).collect()),
            Self::Text(_) | Self::Path(_) | Self::Number(_) | Self::Duration(_) => None,
        }
    }
}

/// The value for an error message, on one line.
impl fmt::Display for Written<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const LONGEST: usize = 80;

        match self {
            Self::Item(item) => match (item.as_str(), item.as_value()) {
                (Some(text), _) => Written::Text(text).fmt(formatter),
                (None, Some(Value::Array(_))) => formatter.write_str("a list"),
                (None, Some(value)) if !value.is_inline_table() => {
                    value.clone().decorated("", "").fmt(formatter)
                }
                _ => formatter.write_str("a table"),
            },
            Self::Variable(value) => Written::Text(&value.to_string_lossy()).fmt(formatter),
            Self::Text(text) => match text.char_indices().nth(LONGEST) {
                Some((end, _)) => write!(formatter, "{:?}…", &text[..end]),
                None => write!(formatter, "{text:?}"),
            },
            Self::Path(path) => Written::Text(&path.to_string_lossy()).fmt(formatter),
            Self::Number(number) => number.fmt(formatter),
            Self::Duration(duration) => write!(formatter, "{duration:?}"),
            Self::List(_) => formatter.write_str("a list"),
        }
    }
}

/// Whether `ripht.toml` can hold `[section]`.
fn is_section(section: &str) -> bool {
    ConfigKey::ALL
        .into_iter()
        .any(|key| key.parts().0 == section)
}

fn section_table<'a>(
    section: &str,
    item: &'a Item,
    path: &Path,
    location: Option<SourceLocation>,
) -> Result<&'a dyn TableLike, ConfigError> {
    item.as_table_like()
        .ok_or_else(|| ConfigError::InvalidSection {
            file: path.to_path_buf(),
            location,
            name: format!("[{section}]"),
        })
}

fn set_php_ini(
    entries: &mut Vec<(String, IniValue)>,
    name: String,
    value: String,
    site: ConfigSourceSite,
) {
    match entries.iter_mut().find(|(known, _)| *known == name) {
        Some((_, entry)) => {
            entry.value = value;
            entry.origin.replace(site);
        }
        None => entries.push((
            name,
            IniValue {
                value,
                origin: ConfigOrigin {
                    winner: site,
                    overridden: Vec::new(),
                },
            },
        )),
    }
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

/// Variables with a setting's prefix that Ripht reads and that set no
/// [`ConfigKey`].
const OTHER_VARIABLES: [&str; 5] = [
    "RIPHT_APP_SERVER_WORKER",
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
        && ConfigKey::of_variable(name).is_none()
        && !OTHER_VARIABLES.contains(&text.as_ref())
}

/// Why [`parse_count`], [`parse_size`] or [`parse_duration`] refuses a text. Its
/// message says what the text must be.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ValueError {
    /// The text is not a number above zero as the function reads it. Holds what it
    /// must be.
    #[error("{0}")]
    Invalid(&'static str),
    /// The number is over the maximum, which this holds as a setting writes it,
    /// such as `128M`.
    #[error("{0} or less")]
    TooLarge(String),
}

/// Parses a whole number from 1 to `maximum`, such as the `4` of `[serve] workers`.
///
/// # Errors
///
/// Returns [`ValueError::Invalid`] for any other text, and
/// [`ValueError::TooLarge`] for a number over `maximum`.
///
/// # Examples
///
/// ```rust
/// use std::num::NonZeroU32;
/// use ripht_app::parse_count;
///
/// assert_eq!(parse_count("4", NonZeroU32::MAX), Ok(NonZeroU32::new(4).unwrap()));
/// assert_eq!(
///     parse_count("0", NonZeroU32::MAX).unwrap_err().to_string(),
///     "a whole number, 1 or higher"
/// );
/// assert_eq!(
///     parse_count("4294967296", NonZeroU32::MAX).unwrap_err().to_string(),
///     "4294967295 or less"
/// );
/// ```
pub fn parse_count<N>(value: &str, maximum: N) -> Result<N, ValueError>
where
    N: fmt::Display + PartialOrd + TryFrom<NonZeroU128>,
{
    let number = whole_number(value, |unit| unit.is_empty().then_some(1))
        .ok_or(ValueError::Invalid("a whole number, 1 or higher"))?;
    let shown = maximum.to_string();

    within(number, maximum, shown)
}

/// Parses a size as `php.ini` writes it: a whole number of bytes from 1 to
/// `maximum`, or one with `K`, `M` or `G` in either case.
///
/// # Errors
///
/// Returns [`ValueError::Invalid`] for any other text, and
/// [`ValueError::TooLarge`] for a size over `maximum`.
///
/// # Examples
///
/// ```rust
/// use ripht_app::{MAX_BODY_BYTES, parse_size};
///
/// assert_eq!(parse_size("128M", MAX_BODY_BYTES), Ok(MAX_BODY_BYTES));
/// assert_eq!(parse_size("4096", MAX_BODY_BYTES).map(|size| size.get()), Ok(4096));
/// assert_eq!(
///     parse_size("1.5G", MAX_BODY_BYTES).unwrap_err().to_string(),
///     "a whole number of bytes above zero, or with K, M, or G, such as 128M"
/// );
/// assert_eq!(
///     parse_size("1G", MAX_BODY_BYTES).unwrap_err().to_string(),
///     "128M or less"
/// );
/// ```
pub fn parse_size(value: &str, maximum: NonZeroUsize) -> Result<NonZeroUsize, ValueError> {
    let bytes = whole_number(value, |unit| match unit {
        "" => Some(1),
        "K" | "k" => Some(1 << 10),
        "M" | "m" => Some(1 << 20),
        "G" | "g" => Some(1 << 30),
        _ => None,
    })
    .ok_or(ValueError::Invalid(
        "a whole number of bytes above zero, or with K, M, or G, such as 128M",
    ))?;

    within(bytes, maximum, size_text(maximum))
}

/// Parses a duration above zero: a whole number with `ms`, `s`, `m`, or `h`, such
/// as `"250ms"` or `"30s"`, up to `1000000h`.
///
/// # Errors
///
/// Returns [`ValueError::Invalid`] for any other text, and
/// [`ValueError::TooLarge`] for a longer duration.
///
/// # Examples
///
/// ```rust
/// use std::time::Duration;
/// use ripht_app::parse_duration;
///
/// assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
/// assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
/// assert_eq!(
///     parse_duration("30").unwrap_err().to_string(),
///     "a whole number above zero with ms, s, m, or h, such as 30s"
/// );
/// ```
pub fn parse_duration(value: &str) -> Result<Duration, ValueError> {
    let milliseconds = whole_number(value, |unit| match unit {
        "ms" => Some(1),
        "s" => Some(1000),
        "m" => Some(60 * 1000),
        "h" => Some(60 * 60 * 1000),
        _ => None,
    })
    .ok_or(ValueError::Invalid(
        "a whole number above zero with ms, s, m, or h, such as 30s",
    ))?;

    no_longer_than_the_longest(Duration::from_millis(
        u64::try_from(milliseconds.get()).unwrap_or(u64::MAX),
    ))
}

/// The number above zero in `text`, times what `unit` makes of the text after it.
/// One too large for the type is its maximum.
fn whole_number(text: &str, unit: impl Fn(&str) -> Option<u128>) -> Option<NonZeroU128> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, rest) = text.split_at(digits);
    let number = match number.parse::<u128>() {
        Err(error) if *error.kind() == IntErrorKind::PosOverflow => u128::MAX,
        number => number.ok()?,
    };

    NonZeroU128::new(number.saturating_mul(unit(rest)?))
}

/// `number`, unless it is over `maximum`, which an error shows as `shown`.
fn within<N>(number: NonZeroU128, maximum: N, shown: String) -> Result<N, ValueError>
where
    N: PartialOrd + TryFrom<NonZeroU128>,
{
    N::try_from(number)
        .ok()
        .filter(|number| *number <= maximum)
        .ok_or(ValueError::TooLarge(shown))
}

fn no_longer_than_the_longest(duration: Duration) -> Result<Duration, ValueError> {
    if duration > Duration::from_secs(LONGEST_HOURS * 60 * 60) {
        return Err(ValueError::TooLarge(format!("{LONGEST_HOURS}h")));
    }

    Ok(duration)
}

/// `bytes` as a setting writes it, in whole mebibytes where it can be.
fn size_text(bytes: NonZeroUsize) -> String {
    match bytes.get() {
        bytes if bytes.is_multiple_of(1 << 20) => format!("{}M", bytes >> 20),
        bytes => bytes.to_string(),
    }
}

/// Parses a network such as `10.0.0.0/8`, or a single IP address, into its
/// address and prefix length.
///
/// An IPv4 address written as IPv6 (`::ffff:10.0.0.0`) takes a prefix of 96 or
/// longer.
///
/// # Examples
///
/// ```rust
/// use ripht_app::parse_network;
///
/// assert_eq!(parse_network("10.0.0.0/8"), Some(([10, 0, 0, 0].into(), 8)));
/// assert_eq!(parse_network("192.0.2.7"), Some(([192, 0, 2, 7].into(), 32)));
/// assert_eq!(parse_network("10.0.0.0/33"), None);
/// ```
pub fn parse_network(value: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = match value.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (value, None),
    };
    let address: IpAddr = address.parse().ok()?;
    let prefixes = match address {
        IpAddr::V4(_) => 0..=32,
        IpAddr::V6(address) if address.to_ipv4_mapped().is_some() => 96..=128,
        IpAddr::V6(_) => 0..=128,
    };
    let prefix = match prefix {
        Some(prefix) if prefix.bytes().all(|byte| byte.is_ascii_digit()) => prefix.parse().ok()?,
        Some(_) => return None,
        None => *prefixes.end(),
    };

    prefixes.contains(&prefix).then_some((address, prefix))
}

/// The header a trusted proxy may set that `name` is, in any case.
fn forwarded_header(name: &str) -> Option<&'static str> {
    [
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-forwarded-port",
    ]
    .into_iter()
    .find(|header| header.eq_ignore_ascii_case(name))
}

fn trace_pattern(pattern: &str) -> Option<String> {
    (!pattern.is_empty() && !pattern.contains('\0')).then(|| pattern.to_owned())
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

fn is_valid_store_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();

    !bytes.is_empty() && !bytes.contains(&0)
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
