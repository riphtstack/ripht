//! Layered `.env` and environment-variable resolution with secret-safe
//! `Debug` output.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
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
/// same variable name, while every key keeps its winning [`EnvVarSource`].
///
/// Cloning an `EnvVars` is cheap (reference-counted), and its [`fmt::Debug`]
/// output prints only source names and counts—never variable values.
///
/// # Examples
///
/// ```rust
/// use std::fs;
/// use ripht_app::EnvVars;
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
/// // Ask which layer won:
/// let app_env = env_vars.get("APP_ENV").expect("APP_ENV is set");
/// assert_eq!(app_env.source().name(), "deploy");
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
    entries: BTreeMap<EnvVarKey, EnvVar>,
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
}

impl fmt::Debug for EnvVars {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVars")
            .field("sources", &self.data.sources)
            .field("entry_count", &self.data.entries.len())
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
/// earlier ones. Validation and file-read errors are deferred until
/// [`build`](Self::build), which returns the first failing layer wrapped in
/// [`EnvVarsBuildError`].
///
/// # Examples
///
/// ```rust
/// use ripht_app::EnvVarsBuilder;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let env_vars = EnvVarsBuilder::default()
///     .values("defaults", [("APP_ENV", "local"), ("LOG_LEVEL", "debug")])
///     .values("staging", [("APP_ENV", "staging")])
///     .build()?;
///
/// assert_eq!(env_vars.var("APP_ENV")?, "staging");
/// assert_eq!(env_vars.var("LOG_LEVEL")?, "debug");
/// assert_eq!(env_vars.sources().len(), 2);
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct EnvVarsBuilder {
    error: Option<EnvVarsBuildError>,
    sources: Vec<EnvVarSource>,
    entries: BTreeMap<EnvVarKey, EnvVar>,
}

impl fmt::Debug for EnvVarsBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVarsBuilder")
            .field("sources", &self.sources)
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

impl EnvVarsBuilder {
    /// Adds a named layer of `(key, value)` pairs.
    ///
    /// Later layers replace earlier values for the same key. If any key or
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
    /// exist. Lines that are not `KEY=value` are ignored.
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
        let entries = parse_dotenv(&bytes, &file.source)?;

        self.sources.push(file.source.clone());
        self.extend_entries(entries);

        Ok(())
    }

    /// Adds the layers and values of an existing [`EnvVars`] on top of this
    /// builder.
    pub fn env_vars(mut self, env_vars: &EnvVars) -> Self {
        self.sources.extend(env_vars.data.sources.iter().cloned());
        self.extend_entries(env_vars.entries().cloned());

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
                entries: self.entries,
            }),
        })
    }

    fn extend_entries(&mut self, entries: impl IntoIterator<Item = EnvVar>) {
        for entry in entries {
            self.entries.remove(&entry.key);
            self.entries.insert(entry.key.clone(), entry);
        }
    }
}

/// Reads the `KEY=value` lines of a `.env` file. Comments and malformed lines
/// are skipped.
fn parse_dotenv(bytes: &[u8], source: &EnvVarSource) -> Result<Vec<EnvVar>, EnvVarInputError> {
    let mut entries = Vec::new();

    for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        let line = trim_start(line);
        let Some(separator) = line.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let (key, value) = (&line[..separator], &line[separator + 1..]);
        if !valid_dotenv_key(key) {
            continue;
        }

        entries.push(EnvVar {
            key: EnvVarKey::new(os_string(key)?)?,
            value: EnvVarValue::new(os_string(strip_quotes(trim(value)))?)?,
            source: source.clone(),
            line: Some(u32::try_from(index + 1).unwrap_or(u32::MAX)),
        });
    }

    Ok(entries)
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

fn trim(value: &[u8]) -> &[u8] {
    std::str::from_utf8(value).map_or_else(|_| value.trim_ascii(), |value| value.trim().as_bytes())
}

fn strip_quotes(value: &[u8]) -> &[u8] {
    match value {
        [b'"', inner @ .., b'"'] | [b'\'', inner @ .., b'\''] => inner,
        _ => value,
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

/// Validation or file-read error produced while assembling [`EnvVars`].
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
