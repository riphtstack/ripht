//! Layered `.env` and environment-variable resolution with source history,
//! dotenv lint diagnostics, filtered views, and secret-safe `Debug` output.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// Immutable, layered environment variables for a PHP application, tracking
/// where every value came from without modifying the parent process environment.
///
/// While [`RiphtConfig`](crate::RiphtConfig) holds Ripht's own serving settings
/// (`ripht.toml`), `EnvVars` holds the application variables your PHP scripts
/// read with `getenv()` or `$_ENV`.
///
/// Build an `EnvVars` with [`EnvVars::builder`], stacking `.env` files and
/// named in-memory layers in order. Later layers override earlier ones for the
/// same variable name, while every key keeps its winning [`EnvVarSource`] and
/// full assignment [`history`](Self::history).
///
/// Cloning an `EnvVars` is cheap (reference-counted), and its [`fmt::Debug`]
/// output prints only source names and counts—never variable values.
///
/// # Examples
///
/// ```rust
/// use std::fs;
/// use ripht_app::{EnvVarPattern, EnvVarSelection, EnvVars};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = tempfile::tempdir()?;
/// let dotenv = dir.path().join(".env");
/// fs::write(&dotenv, "APP_ENV=local\nDB_HOST=127.0.0.1\n")?;
///
/// let env_vars = EnvVars::builder()
///     .dotenv(&dotenv)
///     .values("deploy", [("APP_ENV", "production"), ("APP_DEBUG", "0")])
///     .build()?;
///
/// // Read active values:
/// assert_eq!(env_vars.var("APP_ENV")?, "production");
/// assert_eq!(env_vars.var("DB_HOST")?, "127.0.0.1");
///
/// // Ask which layer won and inspect its override history:
/// let app_env = env_vars.get("APP_ENV").expect("APP_ENV is set");
/// assert_eq!(app_env.source().name(), "deploy");
/// assert_eq!(env_vars.history("APP_ENV").len(), 2);
///
/// // Filter to a subset before passing to a child process:
/// let selection = EnvVarSelection::none().include(EnvVarPattern::prefix("APP_")?);
/// let app_only = env_vars.select(&selection);
/// assert_eq!(app_only.entries().len(), 2);
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Default)]
pub struct EnvVars {
    data: Arc<EnvVarsData>,
}

#[derive(Default)]
struct EnvVarsData {
    sources: Vec<EnvVarSource>,
    assignments: Vec<EnvVar>,
    entries: BTreeMap<EnvVarKey, EnvVar>,
    history: BTreeMap<EnvVarKey, Vec<EnvVar>>,
    issues: Vec<EnvVarIssue>,
}

impl EnvVars {
    /// Starts an [`EnvVarsBuilder`] to stack `.env` files and named layers.
    pub fn builder() -> EnvVarsBuilder {
        EnvVarsBuilder::default()
    }

    /// Returns the active value for `key` as UTF-8.
    ///
    /// # Errors
    ///
    /// Returns [`VarError::NotPresent`] if `key` is unset, or
    /// [`VarError::NotUnicode`] if the stored OS value is not valid UTF-8.
    pub fn var(&self, key: impl AsRef<OsStr>) -> Result<&str, VarError> {
        self.var_os(key)
            .ok_or(VarError::NotPresent)?
            .to_str()
            .ok_or(VarError::NotUnicode)
    }

    /// Returns the active OS-native value for `key`, or `None` if unset.
    pub fn var_os(&self, key: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.get(key).map(|entry| entry.value().as_os_str())
    }

    /// Returns the sources recorded in the exact order they were applied.
    ///
    /// Optional `.env` files that did not exist on disk are omitted.
    pub fn sources(&self) -> &[EnvVarSource] {
        &self.data.sources
    }

    /// Iterates over every active variable in sorted key order.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &EnvVar> {
        self.data.entries.values()
    }

    /// Returns the active [`EnvVar`] entry (value, source, and optional line
    /// number) for `key`, or `None` if unset.
    ///
    /// Key matching is case-sensitive on Unix and case-insensitive on Windows,
    /// matching OS environment semantics.
    pub fn get(&self, key: impl AsRef<OsStr>) -> Option<&EnvVar> {
        let key = key.as_ref();
        self.data
            .entries
            .iter()
            .find(|(candidate, _)| compare_key_bytes(candidate.as_os_str(), key).is_eq())
            .map(|(_, entry)| entry)
    }

    /// Returns every assignment made to `key` across all layers, oldest first
    /// (the last element is the active winner). Returns an empty slice if `key`
    /// was never set.
    pub fn history(&self, key: impl AsRef<OsStr>) -> &[EnvVar] {
        let key = key.as_ref();
        self.data
            .history
            .iter()
            .find(|(candidate, _)| compare_key_bytes(candidate.as_os_str(), key).is_eq())
            .map_or(&[], |(_, entries)| entries.as_slice())
    }

    /// Iterates over every variable name and its complete oldest-to-newest
    /// assignment history, in sorted key order.
    pub fn histories(&self) -> impl ExactSizeIterator<Item = (&EnvVarKey, &[EnvVar])> {
        self.data
            .history
            .iter()
            .map(|(key, entries)| (key, entries.as_slice()))
    }

    /// Returns all dotenv lint warnings and errors recorded while building
    /// these variables (such as BOM prefixes, CRLF endings, duplicate keys, or
    /// malformed lines).
    pub fn issues(&self) -> &[EnvVarIssue] {
        &self.data.issues
    }

    /// Filters active variables using `selection`, returning a borrowed
    /// [`EnvVarsView`] ready to inspect or apply to a [`std::process::Command`].
    pub fn select(&self, selection: &EnvVarSelection) -> EnvVarsView<'_> {
        let entries = self
            .data
            .entries
            .values()
            .filter(|entry| selection.matches(entry.key()))
            .collect();

        EnvVarsView { entries }
    }
}

impl fmt::Debug for EnvVars {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVars")
            .field("sources", &self.data.sources)
            .field("entry_count", &self.data.entries.len())
            .field("issue_count", &self.data.issues.len())
            .finish()
    }
}

/// Error returned by [`EnvVars::var`] when a variable is missing or not valid
/// UTF-8.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VarError {
    /// No variable with that name is set in [`EnvVars`].
    #[error("environment variable is not set")]
    NotPresent,
    /// The variable is set, but its OS-native bytes are not valid UTF-8.
    /// Use [`EnvVars::var_os`] to read it without UTF-8 conversion.
    #[error("environment variable is not UTF-8")]
    NotUnicode,
}

/// A validated OS-native environment variable name (nonempty, with no `=` or
/// NUL bytes).
///
/// Equality and ordering follow platform environment rules: case-sensitive on
/// Unix and case-insensitive ordinal comparison on Windows.
#[derive(Clone)]
pub struct EnvVarKey(OsString);

impl EnvVarKey {
    /// Validates `key` as an environment variable name.
    ///
    /// # Errors
    ///
    /// Returns [`EnvVarInputError::EmptyKey`],
    /// [`EnvVarInputError::KeyContainsEquals`], or
    /// [`EnvVarInputError::KeyContainsNul`].
    pub fn new(key: impl Into<OsString>) -> Result<Self, EnvVarInputError> {
        let key = key.into();
        let bytes = key.as_encoded_bytes();

        if bytes.is_empty() {
            return Err(EnvVarInputError::EmptyKey);
        }
        if bytes.contains(&b'=') {
            return Err(EnvVarInputError::KeyContainsEquals { key });
        }
        if bytes.contains(&0) {
            return Err(EnvVarInputError::KeyContainsNul { key });
        }

        Ok(Self(key))
    }

    /// Returns the validated variable name as an [`OsStr`].
    pub fn as_os_str(&self) -> &OsStr {
        &self.0
    }
}

impl PartialEq for EnvVarKey {
    fn eq(&self, other: &Self) -> bool {
        compare_key_bytes(self.as_os_str(), other.as_os_str()).is_eq()
    }
}

impl Eq for EnvVarKey {}

impl PartialOrd for EnvVarKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for EnvVarKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        compare_key_bytes(self.as_os_str(), other.as_os_str())
    }
}

impl AsRef<OsStr> for EnvVarKey {
    fn as_ref(&self) -> &OsStr {
        self.as_os_str()
    }
}

impl fmt::Debug for EnvVarKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// A validated OS-native environment variable value (contains no NUL bytes).
///
/// Its [`fmt::Debug`] implementation always prints `EnvVarValue(<redacted>)`
/// so secrets cannot leak into debug logs.
#[derive(Clone, Eq, PartialEq)]
pub struct EnvVarValue(OsString);

impl EnvVarValue {
    /// Validates `value` as an environment variable value.
    ///
    /// # Errors
    ///
    /// Returns [`EnvVarInputError::ValueContainsNul`] if `value` contains an
    /// embedded NUL (`\0`) byte.
    pub fn new(value: impl Into<OsString>) -> Result<Self, EnvVarInputError> {
        let value = value.into();

        if value.as_encoded_bytes().contains(&0) {
            return Err(EnvVarInputError::ValueContainsNul);
        }

        Ok(Self(value))
    }

    /// Returns the raw OS-native variable value.
    pub fn as_os_str(&self) -> &OsStr {
        &self.0
    }
}

impl AsRef<OsStr> for EnvVarValue {
    fn as_ref(&self) -> &OsStr {
        self.as_os_str()
    }
}

impl fmt::Debug for EnvVarValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EnvVarValue(<redacted>)")
    }
}

/// Labels one layer passed to [`EnvVarsBuilder`] (for example, `"defaults"`,
/// `"deploy"`, or a `.env` file path).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvVarSource {
    name: String,
    path: Option<PathBuf>,
}

impl EnvVarSource {
    /// Creates a label for an in-memory layer (no file path).
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            path: None,
        }
    }

    /// Creates a label for a file-backed layer such as `.env` or `.env.local`.
    pub fn file(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            path: Some(path.into()),
        }
    }

    /// Returns the human-readable label for this layer.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the file path when this layer came from a file, or `None` for
    /// an in-memory layer.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl From<&str> for EnvVarSource {
    fn from(name: &str) -> Self {
        Self::named(name)
    }
}

impl From<String> for EnvVarSource {
    fn from(name: String) -> Self {
        Self::named(name)
    }
}

/// Error returned by [`EnvVarsBuilder::build`] for the first layer that failed
/// validation or file I/O.
#[derive(Debug, thiserror::Error)]
#[error("environment source {name}: {error}", name = .site.name())]
pub struct EnvVarsBuildError {
    site: EnvVarSource,
    #[source]
    error: EnvVarInputError,
}

impl EnvVarsBuildError {
    /// Returns the [`EnvVarSource`] layer where the error occurred.
    pub fn site(&self) -> &EnvVarSource {
        &self.site
    }

    /// Returns the underlying validation or file-read error.
    pub fn input_error(&self) -> &EnvVarInputError {
        &self.error
    }
}

/// One environment variable assignment, including its name, value, layer
/// source, and (for `.env` files) one-based line number.
///
/// Its [`fmt::Debug`] implementation redacts the value so entries can be
/// logged safely.
#[derive(Clone, Eq, PartialEq)]
pub struct EnvVar {
    key: EnvVarKey,
    value: EnvVarValue,
    source: EnvVarSource,
    line: Option<u32>,
}

impl EnvVar {
    /// Returns the variable name.
    pub fn key(&self) -> &EnvVarKey {
        &self.key
    }

    /// Returns the variable value.
    pub fn value(&self) -> &EnvVarValue {
        &self.value
    }

    /// Returns the layer that supplied this assignment.
    pub fn source(&self) -> &EnvVarSource {
        &self.source
    }

    /// Returns the one-based line number when this assignment came from a
    /// `.env` file, or `None` for in-memory values.
    pub fn line(&self) -> Option<u32> {
        self.line
    }
}

impl fmt::Debug for EnvVar {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVar")
            .field("key", &self.key)
            .field("value", &"<redacted>")
            .field("source", &self.source)
            .field("line", &self.line)
            .finish()
    }
}

/// Severity level of an [`EnvVarIssue`] diagnostic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvVarIssueSeverity {
    /// The file or assignment was still accepted, with a caution worth
    /// reviewing (for example, trailing whitespace or CRLF line endings).
    Warning,
    /// A line or duplicate key violated strict `.env` syntax or policy.
    Error,
}

/// Machine-readable category of an [`EnvVarIssue`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EnvVarIssueKind {
    /// A `.env` file starts with a UTF-8 byte-order mark (`0xEF 0xBB 0xBF`).
    BomPrefix,
    /// A `.env` line ends with `\r\n` instead of `\n`.
    CrlfLineEnding,
    /// A non-blank, non-comment `.env` line has no `=` separator.
    MalformedLine,
    /// A `.env` variable name does not match `[A-Za-z_][A-Za-z0-9_]*`.
    MalformedKey,
    /// The same variable name appears more than once in a single `.env` file.
    DuplicateKey,
    /// A `.env` value has trailing whitespace (Unicode whitespace for UTF-8
    /// lines, ASCII whitespace otherwise).
    TrailingWhitespace,
    /// A `.env` value is empty after trimming surrounding whitespace.
    EmptyValue,
    /// A `.env` value was wrapped in matching `"` or `'` quotes (which are
    /// stripped from the stored value).
    QuotedValue,
    /// A `.env` value contains curly/typographic quotes (`“`, `”`, `‘`, `’`).
    SmartQuotes,
    /// A `.env` value is `"true"`, `"false"`, `"TRUE"`, or `"FALSE"`, which
    /// PHP receives as a string rather than a boolean.
    StringBoolean,
    /// A custom diagnostic category supplied via [`EnvVarsBuilder::issue`].
    Custom(String),
}

impl EnvVarIssueKind {
    /// Returns the stable kebab-case code for this diagnostic category (for
    /// example, `"duplicate-key"` or `"smart-quotes"`).
    pub fn code(&self) -> &str {
        match self {
            Self::BomPrefix => "bom-prefix",
            Self::CrlfLineEnding => "crlf-line-ending",
            Self::MalformedLine => "malformed-line",
            Self::MalformedKey => "malformed-key",
            Self::DuplicateKey => "duplicate-key",
            Self::TrailingWhitespace => "trailing-whitespace",
            Self::EmptyValue => "empty-value",
            Self::QuotedValue => "quoted-value",
            Self::SmartQuotes => "smart-quotes",
            Self::StringBoolean => "string-boolean",
            Self::Custom(code) => code,
        }
    }
}

/// A lint warning or syntax diagnostic recorded while reading `.env` files.
///
/// Issues never store variable values, so they can be printed or logged without
/// exposing secrets.
#[derive(Clone, Eq, PartialEq)]
pub struct EnvVarIssue {
    severity: EnvVarIssueSeverity,
    kind: EnvVarIssueKind,
    message: String,
    key: Option<EnvVarKey>,
    source: Option<EnvVarSource>,
    line: Option<u32>,
}

impl EnvVarIssue {
    /// Creates a custom diagnostic (without storing any variable value) to
    /// attach with [`EnvVarsBuilder::issue`].
    pub fn new(
        severity: EnvVarIssueSeverity,
        kind: EnvVarIssueKind,
        message: impl Into<String>,
        key: Option<EnvVarKey>,
        source: Option<EnvVarSource>,
        line: Option<u32>,
    ) -> Self {
        Self {
            severity,
            kind,
            message: message.into(),
            key,
            source,
            line,
        }
    }

    /// Returns whether this diagnostic is a warning or an error.
    pub fn severity(&self) -> EnvVarIssueSeverity {
        self.severity
    }

    /// Returns the diagnostic category.
    pub fn kind(&self) -> &EnvVarIssueKind {
        &self.kind
    }

    /// Returns the human-readable description of the diagnostic.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the affected variable name, if the line had a valid key.
    pub fn key(&self) -> Option<&EnvVarKey> {
        self.key.as_ref()
    }

    /// Returns the source layer where the issue was found, if known.
    pub fn source(&self) -> Option<&EnvVarSource> {
        self.source.as_ref()
    }

    /// Returns the one-based line number inside a `.env` file, if applicable.
    pub fn line(&self) -> Option<u32> {
        self.line
    }
}

impl fmt::Debug for EnvVarIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVarIssue")
            .field("severity", &self.severity)
            .field("kind", &self.kind)
            .field("key", &self.key)
            .field("source", &self.source)
            .field("line", &self.line)
            .finish()
    }
}

/// Controls how [`EnvVarsBuilder`] reports a variable defined more than once
/// inside the same `.env` file.
///
/// Regardless of policy, the later line in the file becomes the active value.
/// Overriding a key across *different* layers is normal and never triggers a
/// duplicate-key diagnostic.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DuplicateKeyPolicy {
    /// Record an [`EnvVarIssueSeverity::Warning`] and keep the later value.
    #[default]
    Warning,
    /// Record an [`EnvVarIssueSeverity::Error`] and keep the later value.
    Error,
    /// Keep the later value without recording any diagnostic.
    Silent,
}

/// Describes a `.env` file input with a custom [`EnvVarSource`] label and
/// whether a missing file is an error or skipped silently.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DotenvFile {
    source: EnvVarSource,
    required: bool,
}

impl DotenvFile {
    /// Creates an optional `.env` input: if `path` does not exist on disk,
    /// [`EnvVarsBuilder::dotenv_file`] skips it without error.
    pub fn optional(source: EnvVarSource, path: impl Into<PathBuf>) -> Self {
        Self {
            source: EnvVarSource::file(source.name, path),
            required: false,
        }
    }

    /// Creates a required `.env` input: if `path` does not exist on disk,
    /// [`EnvVarsBuilder::build`] returns
    /// [`EnvVarInputError::RequiredFileMissing`].
    pub fn required(source: EnvVarSource, path: impl Into<PathBuf>) -> Self {
        Self {
            source: EnvVarSource::file(source.name, path),
            required: true,
        }
    }

    /// Returns the source label and path for this `.env` file.
    pub fn source(&self) -> &EnvVarSource {
        &self.source
    }

    /// Returns `true` if a missing file should fail [`EnvVarsBuilder::build`].
    pub fn is_required(&self) -> bool {
        self.required
    }
}

/// Stacks `.env` files and named in-memory layers into an immutable
/// [`EnvVars`].
///
/// Layers are applied in the exact order you add them—later layers override
/// earlier ones, and every variable records its full history. Validation and
/// file-read errors are deferred until [`build`](Self::build), which returns
/// the first failing layer wrapped in [`EnvVarsBuildError`].
///
/// # Examples
///
/// ```rust
/// use ripht_app::{DuplicateKeyPolicy, EnvVarsBuilder};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let env_vars = EnvVarsBuilder::default()
///     .duplicate_keys(DuplicateKeyPolicy::Warning)
///     .values("defaults", [("APP_ENV", "local"), ("LOG_LEVEL", "debug")])
///     .values("staging", [("APP_ENV", "staging")])
///     .build()?;
///
/// assert_eq!(env_vars.var("APP_ENV")?, "staging");
/// assert_eq!(env_vars.var("LOG_LEVEL")?, "debug");
/// assert_eq!(env_vars.history("APP_ENV").len(), 2);
/// assert_eq!(env_vars.sources().len(), 2);
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct EnvVarsBuilder {
    error: Option<EnvVarsBuildError>,
    duplicate_keys: DuplicateKeyPolicy,
    sources: Vec<EnvVarSource>,
    assignments: Vec<EnvVar>,
    entries: BTreeMap<EnvVarKey, EnvVar>,
    history: BTreeMap<EnvVarKey, Vec<EnvVar>>,
    issues: Vec<EnvVarIssue>,
}

impl fmt::Debug for EnvVarsBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVarsBuilder")
            .field("duplicate_keys", &self.duplicate_keys)
            .field("sources", &self.sources)
            .field("assignment_count", &self.assignments.len())
            .field("issue_count", &self.issues.len())
            .finish()
    }
}

impl EnvVarsBuilder {
    /// Sets how duplicate keys inside subsequently added `.env` files are
    /// reported. Defaults to [`DuplicateKeyPolicy::Warning`].
    pub fn duplicate_keys(mut self, policy: DuplicateKeyPolicy) -> Self {
        self.duplicate_keys = policy;
        self
    }

    /// Adds a named layer of `(key, value)` pairs.
    ///
    /// Later layers replace earlier effective values for the same key while
    /// keeping the previous assignment in [`EnvVars::history`]. If any key or
    /// value is invalid (empty key, `=` in key, or NUL byte), the error is
    /// recorded and returned by [`build`](Self::build).
    pub fn values<I, K, V>(mut self, source: impl Into<EnvVarSource>, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        if self.error.is_none() {
            let site = source.into();
            if let Err(error) = self.insert_values(&site, values) {
                self.error = Some(EnvVarsBuildError { site, error });
            }
        }
        self
    }

    fn insert_values<I, K, V>(
        &mut self,
        source: &EnvVarSource,
        values: I,
    ) -> Result<(), EnvVarInputError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        let entries = values
            .into_iter()
            .map(|(key, value)| {
                Ok(EnvVar {
                    key: EnvVarKey::new(key)?,
                    value: EnvVarValue::new(value)?,
                    source: source.clone(),
                    line: None,
                })
            })
            .collect::<Result<Vec<_>, EnvVarInputError>>()?;

        self.sources.push(source.clone());
        self.extend_entries(entries);

        Ok(())
    }

    /// Reads an optional `.env` file at `path`, skipping it if it does not
    /// exist.
    ///
    /// The file's display path is used as its [`EnvVarSource::name`]. To give
    /// the layer a custom label, use [`dotenv_file`](Self::dotenv_file).
    pub fn dotenv(self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        self.dotenv_file(DotenvFile::optional(
            EnvVarSource::named(path.display().to_string()),
            path,
        ))
    }

    /// Reads a required `.env` file at `path`; if it is missing,
    /// [`build`](Self::build) returns [`EnvVarInputError::RequiredFileMissing`].
    pub fn dotenv_required(self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        self.dotenv_file(DotenvFile::required(
            EnvVarSource::named(path.display().to_string()),
            path,
        ))
    }

    /// Reads a `.env` file with an explicit [`DotenvFile`] label and
    /// required/optional policy.
    pub fn dotenv_file(mut self, file: DotenvFile) -> Self {
        if self.error.is_none()
            && let Err(error) = self.insert_dotenv(&file)
        {
            self.error = Some(EnvVarsBuildError {
                site: file.source,
                error,
            });
        }
        self
    }

    fn insert_dotenv(&mut self, file: &DotenvFile) -> Result<(), EnvVarInputError> {
        let bytes = match std::fs::read(
            file.source
                .path()
                .expect("dotenv sources always have a path"),
        ) {
            Ok(bytes) => bytes,
            Err(error) if !file.required && error.kind() == io::ErrorKind::NotFound => {
                return Ok(());
            }
            Err(error) if file.required && error.kind() == io::ErrorKind::NotFound => {
                return Err(EnvVarInputError::RequiredFileMissing {
                    path: file.source.path.clone().expect("dotenv path"),
                });
            }
            Err(source) => {
                return Err(EnvVarInputError::ReadFile {
                    path: file.source.path.clone().expect("dotenv path"),
                    source,
                });
            }
        };
        let parsed = parse_dotenv(&bytes, &file.source, self.duplicate_keys)?;

        self.sources.push(file.source.clone());
        self.issues.extend(parsed.issues);
        self.extend_entries(parsed.entries);

        Ok(())
    }

    /// Appends every layer, assignment history, and diagnostic from an
    /// existing [`EnvVars`] on top of this builder.
    pub fn env_vars(mut self, env_vars: &EnvVars) -> Self {
        self.sources.extend(env_vars.data.sources.iter().cloned());
        self.issues.extend(env_vars.data.issues.iter().cloned());
        self.extend_entries(env_vars.data.assignments.iter().cloned());

        self
    }

    /// Records a custom [`EnvVarIssue`] alongside any dotenv lint diagnostics.
    pub fn issue(mut self, issue: EnvVarIssue) -> Self {
        self.issues.push(issue);
        self
    }

    /// Finalizes the layered [`EnvVars`].
    ///
    /// # Errors
    ///
    /// Returns [`EnvVarsBuildError`] for the first invalid key/value or
    /// unreadable/missing required `.env` file encountered while configuring
    /// this builder.
    pub fn build(self) -> Result<EnvVars, EnvVarsBuildError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(EnvVars {
            data: Arc::new(EnvVarsData {
                sources: self.sources,
                assignments: self.assignments,
                entries: self.entries,
                history: self.history,
                issues: self.issues,
            }),
        })
    }

    fn extend_entries(&mut self, entries: impl IntoIterator<Item = EnvVar>) {
        for entry in entries {
            self.assignments.push(entry.clone());
            let mut history = self.history.remove(&entry.key).unwrap_or_default();
            history.push(entry.clone());
            self.history.insert(entry.key.clone(), history);
            self.entries.remove(&entry.key);
            self.entries.insert(entry.key.clone(), entry);
        }
    }
}

struct ParsedDotenv {
    entries: Vec<EnvVar>,
    issues: Vec<EnvVarIssue>,
}

fn parse_dotenv(
    bytes: &[u8],
    source: &EnvVarSource,
    duplicate_keys: DuplicateKeyPolicy,
) -> Result<ParsedDotenv, EnvVarInputError> {
    let mut entries = Vec::new();
    let mut issues = Vec::new();
    let mut seen = BTreeSet::new();

    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        issues.push(issue(
            EnvVarIssueSeverity::Warning,
            EnvVarIssueKind::BomPrefix,
            "file starts with a UTF-8 BOM",
            None,
            source,
            Some(1),
        ));
    }

    for (index, raw_line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        let line_number = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let (line, crlf) = raw_line
            .strip_suffix(b"\r")
            .map_or((raw_line, false), |line| (line, true));

        if crlf {
            issues.push(issue(
                EnvVarIssueSeverity::Warning,
                EnvVarIssueKind::CrlfLineEnding,
                "line uses CRLF line ending",
                None,
                source,
                Some(line_number),
            ));
        }

        let content = trim_start(line);
        if trim_end(content).is_empty() || content.starts_with(b"#") {
            continue;
        }

        let Some(separator) = content.iter().position(|byte| *byte == b'=') else {
            issues.push(issue(
                EnvVarIssueSeverity::Error,
                EnvVarIssueKind::MalformedLine,
                "line is not KEY=value",
                None,
                source,
                Some(line_number),
            ));

            continue;
        };
        let key_bytes = &content[..separator];
        if !valid_dotenv_key(key_bytes) {
            issues.push(issue(
                EnvVarIssueSeverity::Error,
                EnvVarIssueKind::MalformedKey,
                "line contains an invalid environment name",
                os_string(key_bytes)
                    .ok()
                    .and_then(|key| EnvVarKey::new(key).ok()),
                source,
                Some(line_number),
            ));

            continue;
        }

        let key = EnvVarKey::new(os_string(key_bytes)?)?;
        if !seen.insert(key.clone()) {
            let severity = match duplicate_keys {
                DuplicateKeyPolicy::Warning => Some(EnvVarIssueSeverity::Warning),
                DuplicateKeyPolicy::Error => Some(EnvVarIssueSeverity::Error),
                DuplicateKeyPolicy::Silent => None,
            };

            if let Some(severity) = severity {
                issues.push(issue(
                    severity,
                    EnvVarIssueKind::DuplicateKey,
                    "environment name is defined more than once in this file",
                    Some(key.clone()),
                    source,
                    Some(line_number),
                ));
            }
        }

        let original = &content[separator + 1..];
        let trimmed = trim(original);
        if original != trim_end(original) {
            issues.push(issue(
                EnvVarIssueSeverity::Warning,
                EnvVarIssueKind::TrailingWhitespace,
                "environment value has trailing whitespace",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if trimmed.is_empty() {
            issues.push(issue(
                EnvVarIssueSeverity::Warning,
                EnvVarIssueKind::EmptyValue,
                "environment value is empty",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if quoted(trimmed) {
            issues.push(issue(
                EnvVarIssueSeverity::Warning,
                EnvVarIssueKind::QuotedValue,
                "environment value is quoted",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if std::str::from_utf8(trimmed).is_ok_and(|value| value.contains(['“', '”', '‘', '’']))
        {
            issues.push(issue(
                EnvVarIssueSeverity::Warning,
                EnvVarIssueKind::SmartQuotes,
                "environment value uses smart quotes",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if matches!(trimmed, b"true" | b"false" | b"TRUE" | b"FALSE") {
            issues.push(issue(
                EnvVarIssueSeverity::Warning,
                EnvVarIssueKind::StringBoolean,
                "environment value looks like a string boolean",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }

        entries.push(EnvVar {
            key,
            value: EnvVarValue::new(os_string(strip_quotes(trimmed))?)?,
            source: source.clone(),
            line: Some(line_number),
        });
    }

    Ok(ParsedDotenv { entries, issues })
}

fn issue(
    severity: EnvVarIssueSeverity,
    kind: EnvVarIssueKind,
    message: &str,
    key: Option<EnvVarKey>,
    source: &EnvVarSource,
    line: Option<u32>,
) -> EnvVarIssue {
    EnvVarIssue::new(severity, kind, message, key, Some(source.clone()), line)
}

fn valid_dotenv_key(key: &[u8]) -> bool {
    let Some((first, rest)) = key.split_first() else {
        return false;
    };

    (*first == b'_' || first.is_ascii_alphabetic())
        && rest
            .iter()
            .all(|byte| *byte == b'_' || byte.is_ascii_alphanumeric())
}

fn trim_start(value: &[u8]) -> &[u8] {
    std::str::from_utf8(value).map_or_else(
        |_| value.trim_ascii_start(),
        |value| value.trim_start().as_bytes(),
    )
}

fn trim_end(value: &[u8]) -> &[u8] {
    std::str::from_utf8(value).map_or_else(
        |_| value.trim_ascii_end(),
        |value| value.trim_end().as_bytes(),
    )
}

fn trim(value: &[u8]) -> &[u8] {
    std::str::from_utf8(value).map_or_else(|_| value.trim_ascii(), |value| value.trim().as_bytes())
}

fn quoted(value: &[u8]) -> bool {
    value.len() >= 2
        && matches!(
            (value.first(), value.last()),
            (Some(b'\"'), Some(b'\"')) | (Some(b'\''), Some(b'\''))
        )
}

fn strip_quotes(value: &[u8]) -> &[u8] {
    if quoted(value) {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

#[cfg(unix)]
fn os_string(bytes: &[u8]) -> Result<OsString, EnvVarInputError> {
    use std::os::unix::ffi::OsStringExt;

    Ok(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn os_string(bytes: &[u8]) -> Result<OsString, EnvVarInputError> {
    String::from_utf8(bytes.to_vec())
        .map(OsString::from)
        .map_err(|_| EnvVarInputError::InvalidFileEncoding)
}

/// A validated exact-name or prefix rule used by [`EnvVarSelection`] to pick
/// variables out of an [`EnvVars`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvVarPattern {
    kind: EnvVarPatternKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum EnvVarPatternKind {
    Exact(EnvVarKey),
    Prefix(OsString),
}

impl EnvVarPattern {
    /// Matches one exact variable name (case-sensitive on Unix,
    /// case-insensitive on Windows).
    ///
    /// # Errors
    ///
    /// Returns an [`EnvVarInputError`] if `key` is empty or contains `=` or a
    /// NUL byte.
    pub fn exact(key: impl Into<OsString>) -> Result<Self, EnvVarInputError> {
        EnvVarKey::new(key).map(|key| Self {
            kind: EnvVarPatternKind::Exact(key),
        })
    }

    /// Matches every variable whose name starts with `prefix` (for example,
    /// `"APP_"` or `"DB_"`).
    ///
    /// # Errors
    ///
    /// Returns [`EnvVarInputError::InvalidPattern`] if `prefix` is empty or
    /// contains `=` or a NUL byte.
    pub fn prefix(prefix: impl Into<OsString>) -> Result<Self, EnvVarInputError> {
        let prefix = prefix.into();
        let bytes = prefix.as_encoded_bytes();

        if bytes.is_empty() || bytes.contains(&b'=') || bytes.contains(&0) {
            return Err(EnvVarInputError::InvalidPattern { pattern: prefix });
        }

        Ok(Self {
            kind: EnvVarPatternKind::Prefix(prefix),
        })
    }

    fn matches(&self, key: &EnvVarKey) -> bool {
        match &self.kind {
            EnvVarPatternKind::Exact(expected) => expected == key,
            EnvVarPatternKind::Prefix(prefix) => key_has_prefix(key.as_os_str(), prefix),
        }
    }
}

#[cfg(not(windows))]
fn compare_key_bytes(left: &OsStr, right: &OsStr) -> std::cmp::Ordering {
    left.as_encoded_bytes().cmp(right.as_encoded_bytes())
}

#[cfg(windows)]
fn compare_key_bytes(left: &OsStr, right: &OsStr) -> std::cmp::Ordering {
    use std::os::windows::ffi::OsStrExt;

    compare_windows_key_units(
        &left.encode_wide().collect::<Vec<_>>(),
        &right.encode_wide().collect::<Vec<_>>(),
    )
}

#[cfg(not(windows))]
fn key_has_prefix(key: &OsStr, prefix: &OsStr) -> bool {
    key.as_encoded_bytes()
        .starts_with(prefix.as_encoded_bytes())
}

#[cfg(windows)]
fn key_has_prefix(key: &OsStr, prefix: &OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;

    let key = key.encode_wide().collect::<Vec<_>>();
    let prefix = prefix.encode_wide().collect::<Vec<_>>();

    key.len() >= prefix.len() && compare_windows_key_units(&key[..prefix.len()], &prefix).is_eq()
}

#[cfg(windows)]
fn compare_windows_key_units(left: &[u16], right: &[u16]) -> std::cmp::Ordering {
    use windows_sys::Win32::Globalization::{
        CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal,
    };

    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return left.cmp(right);
    };

    // SAFETY: both pointers remain valid for the checked slice lengths, and
    // CompareStringOrdinal does not retain either pointer.
    let result =
        unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };

    match result {
        CSTR_LESS_THAN => std::cmp::Ordering::Less,
        CSTR_EQUAL => std::cmp::Ordering::Equal,
        CSTR_GREATER_THAN => std::cmp::Ordering::Greater,
        _ => panic!(
            "comparing Windows environment names failed: {}",
            io::Error::last_os_error()
        ),
    }
}

/// Filter describing which variables from [`EnvVars`] to expose in an
/// [`EnvVarsView`].
///
/// Start from [`EnvVarSelection::all`] to expose everything, or from
/// [`EnvVarSelection::none`] and chain [`include`](Self::include) with
/// [`EnvVarPattern::exact`] / [`EnvVarPattern::prefix`] rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvVarSelection {
    all: bool,
    patterns: Vec<EnvVarPattern>,
}

impl EnvVarSelection {
    /// Matches every active variable in [`EnvVars`].
    pub fn all() -> Self {
        Self {
            all: true,
            patterns: Vec::new(),
        }
    }

    /// Starts with an empty allowlist; add rules with [`include`](Self::include).
    pub fn none() -> Self {
        Self {
            all: false,
            patterns: Vec::new(),
        }
    }

    /// Adds an exact-name or prefix rule to this selection.
    pub fn include(mut self, pattern: EnvVarPattern) -> Self {
        self.patterns.push(pattern);
        self
    }

    fn matches(&self, key: &EnvVarKey) -> bool {
        self.all || self.patterns.iter().any(|pattern| pattern.matches(key))
    }
}

/// A filtered, read-only view over [`EnvVars`] ready to inspect or pass to a
/// child [`std::process::Command`].
///
/// Created by [`EnvVars::select`]. Its [`fmt::Debug`] output prints only the
/// number of selected variables, never their values.
pub struct EnvVarsView<'env_vars> {
    entries: Vec<&'env_vars EnvVar>,
}

impl<'env_vars> EnvVarsView<'env_vars> {
    /// Returns the selected [`EnvVar`] entries in sorted key order.
    pub fn entries(&self) -> &[&'env_vars EnvVar] {
        &self.entries
    }

    /// Iterates over the selected `(name, value)` pairs as OS-native strings.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&'env_vars OsStr, &'env_vars OsStr)> {
        self.entries
            .iter()
            .map(|entry| (entry.key().as_os_str(), entry.value().as_os_str()))
    }

    /// Clears `command`'s inherited environment and sets only the variables in
    /// this view.
    pub fn replace_command(&self, command: &mut Command) {
        command.env_clear();
        command.envs(self.iter());
    }

    /// Adds or overwrites the variables in this view on `command` while
    /// keeping `command`'s other inherited variables intact.
    pub fn overlay_command(&self, command: &mut Command) {
        command.envs(self.iter());
    }
}

impl fmt::Debug for EnvVarsView<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVarsView")
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

/// Validation or file-read error produced while assembling [`EnvVars`] or
/// constructing an [`EnvVarPattern`].
///
/// Its [`fmt::Debug`] implementation omits variable names and values that
/// might contain sensitive input.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum EnvVarInputError {
    /// An environment variable name was empty.
    #[error("environment name is empty")]
    EmptyKey,
    /// An environment variable name contained an `=` character.
    #[error("environment name contains '='")]
    KeyContainsEquals {
        /// The rejected variable name.
        key: OsString,
    },
    /// An environment variable name contained an embedded NUL (`\0`) byte.
    #[error("environment name contains a NUL byte")]
    KeyContainsNul {
        /// The rejected variable name.
        key: OsString,
    },
    /// An environment variable value contained an embedded NUL (`\0`) byte.
    #[error("environment value contains a NUL byte")]
    ValueContainsNul,
    /// A prefix passed to [`EnvVarPattern::prefix`] was empty or contained `=`
    /// or a NUL byte.
    #[error("invalid environment selection pattern")]
    InvalidPattern {
        /// The rejected prefix pattern.
        pattern: OsString,
    },
    /// A file added via [`EnvVarsBuilder::dotenv_required`] or
    /// [`DotenvFile::required`] did not exist on disk.
    #[error("required environment file does not exist: {path}")]
    RequiredFileMissing {
        /// Path to the missing `.env` file.
        path: PathBuf,
    },
    /// A `.env` file existed (or could not be queried) and failed to read.
    #[error("failed to read environment file {path}: {source}")]
    ReadFile {
        /// Path to the unreadable `.env` file.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// A `.env` file contained non-UTF-8 bytes on a platform where environment
    /// strings must be UTF-8 (non-Unix targets).
    #[cfg(not(unix))]
    #[error("environment file is not valid UTF-8 on this platform")]
    InvalidFileEncoding,
}

impl fmt::Debug for EnvVarInputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyKey => formatter.write_str("EmptyKey"),
            Self::KeyContainsEquals { .. } => formatter.write_str("KeyContainsEquals"),
            Self::KeyContainsNul { .. } => formatter.write_str("KeyContainsNul"),
            Self::ValueContainsNul => formatter.write_str("ValueContainsNul"),
            Self::InvalidPattern { .. } => formatter.write_str("InvalidPattern"),
            Self::RequiredFileMissing { path } => formatter
                .debug_struct("RequiredFileMissing")
                .field("path", path)
                .finish(),
            Self::ReadFile { path, source } => formatter
                .debug_struct("ReadFile")
                .field("path", path)
                .field("source", source)
                .finish(),
            #[cfg(not(unix))]
            Self::InvalidFileEncoding => formatter.write_str("InvalidFileEncoding"),
        }
    }
}
