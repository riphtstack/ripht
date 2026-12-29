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
/// While [`Config`](crate::Config) holds Ripht's own serving settings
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
    inner: Arc<EnvVarsInner>,
}

#[derive(Default)]
struct EnvVarsInner {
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
    /// [`VarError::NotUtf8`] if the stored OS value is not valid UTF-8.
    pub fn var(&self, key: impl AsRef<OsStr>) -> Result<&str, VarError> {
        self.var_os(key)
            .ok_or(VarError::NotPresent)?
            .to_str()
            .ok_or(VarError::NotUtf8)
    }

    /// Returns the active OS-native value for `key`, or `None` if unset.
    pub fn var_os(&self, key: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.get(key).map(|entry| entry.value().as_os_str())
    }

    /// Returns the sources recorded in the exact order they were applied.
    ///
    /// Optional `.env` files that did not exist on disk are omitted.
    pub fn sources(&self) -> &[EnvVarSource] {
        &self.inner.sources
    }

    /// Iterates over every active variable in sorted key order.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &EnvVar> {
        self.inner.entries.values()
    }

    /// Returns the active [`EnvVar`] entry (value, source, and optional line
    /// number) for `key`, or `None` if unset.
    ///
    /// Key matching is case-sensitive on Unix and case-insensitive on Windows,
    /// matching OS environment semantics.
    pub fn get(&self, key: impl AsRef<OsStr>) -> Option<&EnvVar> {
        self.inner
            .entries
            .get(&EnvVarKey(key.as_ref().to_os_string()))
    }
}

impl fmt::Debug for EnvVars {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvVars")
            .field("sources", &self.inner.sources)
            .field("entry_count", &self.inner.entries.len())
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
    NotUtf8,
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
#[derive(Debug)]
pub struct EnvVarsBuildError {
    site: Box<EnvVarSource>,
    error: EnvVarInputError,
}

impl fmt::Display for EnvVarsBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.site.path.is_none() {
            write!(formatter, "environment source {}: ", self.site.name)?;
        }
        self.error.fmt(formatter)
    }
}

impl std::error::Error for EnvVarsBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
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
    name: String,
    path: PathBuf,
    required: bool,
}

impl DotenvFile {
    /// Creates an optional `.env` input: if `path` does not exist on disk,
    /// [`EnvVarsBuilder::dotenv_file`] skips it without error.
    pub fn optional(source: EnvVarSource, path: impl Into<PathBuf>) -> Self {
        Self {
            name: source.name,
            path: path.into(),
            required: false,
        }
    }

    /// Creates a required `.env` input: if `path` does not exist on disk,
    /// [`EnvVarsBuilder::build`] returns
    /// [`EnvVarInputError::RequiredFileMissing`].
    pub fn required(source: EnvVarSource, path: impl Into<PathBuf>) -> Self {
        Self {
            required: true,
            ..Self::optional(source, path)
        }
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
                self.error = Some(EnvVarsBuildError {
                    site: Box::new(site),
                    error,
                });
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
    /// - A line is `NAME=value` or `export NAME=value`, with spaces allowed
    ///   around `=`. The last line that sets a name wins.
    /// - `#` starts a comment, also after a value, except inside quotes.
    /// - A value with a space needs quotes. A quoted value may span lines.
    /// - `"..."` reads `\n`, `\r`, `\t`, `\f`, `\v`, `\"`, `\\` and `\$`; `'...'`
    ///   and a value without quotes keep every backslash.
    /// - `${NAME}` becomes the value of `NAME` from an earlier line or an earlier
    ///   layer of this builder, and stays as written when neither has one. It is
    ///   ordinary text in `'...'`. The process environment is not read.
    ///
    /// A line that breaks these rules is an error from [`build`](Self::build)
    /// that names the file and the line.
    ///
    /// The file's display path is used as its [`EnvVarSource::name`]. To give
    /// the layer a custom label, use [`dotenv_file`](Self::dotenv_file).
    pub fn dotenv(self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        self.dotenv_file(DotenvFile::optional(
            EnvVarSource::named(dunce::simplified(path).display().to_string()),
            path,
        ))
    }

    /// Reads a required `.env` file at `path`; if it is missing,
    /// [`build`](Self::build) returns [`EnvVarInputError::RequiredFileMissing`].
    pub fn dotenv_required(self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        self.dotenv_file(DotenvFile::required(
            EnvVarSource::named(dunce::simplified(path).display().to_string()),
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
                site: Box::new(EnvVarSource::file(file.name, file.path)),
                error,
            });
        }
        self
    }

    fn insert_dotenv(&mut self, file: &DotenvFile) -> Result<(), EnvVarInputError> {
        let bytes = match std::fs::read(&file.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return if file.required {
                    Err(EnvVarInputError::RequiredFileMissing {
                        path: file.path.clone(),
                    })
                } else {
                    Ok(())
                };
            }
            Err(source) => {
                return Err(EnvVarInputError::ReadFile {
                    path: file.path.clone(),
                    source,
                });
            }
        };
        let source = EnvVarSource::file(&file.name, &file.path);
        let entries = parse_dotenv(&bytes, &source, &file.path, &self.entries)?;

        self.sources.push(source);
        self.extend_entries(entries.into_values());

        Ok(())
    }

    /// Adds the layers and values of an existing [`EnvVars`] on top of this
    /// builder.
    pub fn env_vars(mut self, env_vars: &EnvVars) -> Self {
        self.sources.extend(env_vars.inner.sources.iter().cloned());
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
            inner: Arc::new(EnvVarsInner {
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

/// Reads the text of the `.env` file at `path`, whose `${NAME}` references may
/// name a variable of the `earlier` layers.
fn parse_dotenv(
    bytes: &[u8],
    source: &EnvVarSource,
    path: &Path,
    earlier: &BTreeMap<EnvVarKey, EnvVar>,
) -> Result<BTreeMap<EnvVarKey, EnvVar>, EnvVarInputError> {
    let text = dotenv_text(bytes);
    let mut reader = DotenvReader {
        rest: &text,
        line: 1,
    };
    let mut entries = BTreeMap::new();

    loop {
        reader.take_until(|byte| !is_space(byte));
        let line = reader.line;
        match reader.rest.first() {
            None => return Ok(entries),
            Some(b'#') => {
                reader.take_until(|byte| byte == b'\n');
                continue;
            }
            Some(_) => {}
        }

        let name = reader.take_until(|byte| matches!(byte, b'=' | b'\n'));
        let key = dotenv_name(name).ok_or_else(|| EnvVarInputError::InvalidDotenvName {
            path: path.to_path_buf(),
            line,
        })?;
        if reader.rest.first() != Some(&b'=') {
            entries.remove(&key);
            continue;
        }

        reader.next();
        let value = reader
            .value()
            .and_then(|value| value.expand(|name| entries.get(name).or_else(|| earlier.get(name))))
            .map_err(|problem| EnvVarInputError::InvalidDotenvValue {
                path: path.to_path_buf(),
                line,
                key: key.clone(),
                problem,
            })?;
        entries.insert(
            key.clone(),
            EnvVar {
                key,
                value,
                source: source.clone(),
                line: Some(line),
            },
        );
    }
}

/// `bytes` without a byte order mark, and with `\n` for every line end.
fn dotenv_text(bytes: &[u8]) -> Vec<u8> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut text = Vec::with_capacity(bytes.len());

    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => {}
            b'\r' => text.push(b'\n'),
            byte => text.push(*byte),
        }
    }

    text
}

fn dotenv_name(text: &[u8]) -> Option<EnvVarKey> {
    let name = std::str::from_utf8(text).ok()?.trim_matches(is_space_char);
    let name = name
        .strip_prefix("export")
        .filter(|rest| rest.starts_with(is_space_char))
        .map_or(name, |rest| rest.trim_start_matches(is_space_char));
    let name = ['"', '\'']
        .iter()
        .find_map(|quote| name.strip_prefix(*quote)?.strip_suffix(*quote))
        .unwrap_or(name);
    let is_valid = !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '_' | '.'));

    is_valid.then(|| EnvVarKey(name.into()))
}

/// The unread text of a `.env` file and the line it starts on.
struct DotenvReader<'a> {
    rest: &'a [u8],
    line: u32,
}

impl<'a> DotenvReader<'a> {
    fn next(&mut self) -> Option<u8> {
        let (byte, rest) = self.rest.split_first()?;
        self.rest = rest;
        self.line += u32::from(*byte == b'\n');

        Some(*byte)
    }

    fn take_until(&mut self, stops: impl Fn(u8) -> bool) -> &'a [u8] {
        let rest = self.rest;
        let mut length = 0;
        while self.rest.first().is_some_and(|byte| !stops(*byte)) {
            self.next();
            length += 1;
        }

        &rest[..length]
    }

    /// Reads the value after `=`, and the rest of its last line.
    fn value(&mut self) -> Result<DotenvValue, DotenvProblem> {
        let ends_padding = |byte| byte == b'\n' || !is_space(byte);
        self.take_until(ends_padding);

        let (value, text_after) = match self.rest.first() {
            Some(b'"') => (self.double_quoted()?, DotenvProblem::TextAfterQuote),
            Some(b'\'') => (self.single_quoted()?, DotenvProblem::TextAfterQuote),
            _ => {
                let mut value = DotenvValue::default();
                value.push(self.take_until(|byte| is_space(byte) || byte == b'#'));
                (value, DotenvProblem::SpaceWithoutQuotes)
            }
        };

        self.take_until(ends_padding);
        match self.rest.first() {
            None | Some(b'\n') => {}
            Some(b'#') => {
                self.take_until(|byte| byte == b'\n');
            }
            Some(_) => return Err(text_after),
        }

        Ok(value)
    }

    fn single_quoted(&mut self) -> Result<DotenvValue, DotenvProblem> {
        self.next();
        let text = self.take_until(|byte| byte == b'\'').to_vec();
        self.next().ok_or(DotenvProblem::MissingQuote)?;

        Ok(DotenvValue {
            text,
            references: Vec::new(),
        })
    }

    fn double_quoted(&mut self) -> Result<DotenvValue, DotenvProblem> {
        self.next();
        let mut value = DotenvValue::default();

        loop {
            value.push(self.take_until(|byte| matches!(byte, b'"' | b'\\')));
            if self.next().ok_or(DotenvProblem::MissingQuote)? == b'"' {
                return Ok(value);
            }
            let escaped = match self.next().ok_or(DotenvProblem::MissingQuote)? {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'f' => 0x0C,
                b'v' => 0x0B,
                byte @ (b'"' | b'\\' | b'$') => byte,
                _ => return Err(DotenvProblem::UnknownEscape),
            };
            value.text.push(escaped);
        }
    }
}

/// A value with its quotes and escapes read, and the position of each `$` that
/// may start a `${NAME}`.
#[derive(Default)]
struct DotenvValue {
    text: Vec<u8>,
    references: Vec<usize>,
}

impl DotenvValue {
    fn push(&mut self, text: &[u8]) {
        let start = self.text.len();
        let dollars = text.iter().enumerate().filter(|(_, byte)| **byte == b'$');
        self.references
            .extend(dollars.map(|(index, _)| start + index));
        self.text.extend_from_slice(text);
    }

    /// Replaces from the last `${NAME}` to the first, so a name may itself
    /// hold a reference and the text of a variable is never read again.
    fn expand<'a>(
        mut self,
        variable: impl Fn(&EnvVarKey) -> Option<&'a EnvVar>,
    ) -> Result<EnvVarValue, DotenvProblem> {
        for start in self.references.into_iter().rev() {
            let Some(name) = reference_name(&self.text[start..]) else {
                continue;
            };
            let end = start + "${}".len() + name.len();
            if let Some(found) = variable(&EnvVarKey(name.into())) {
                let found = found.value.as_os_str().as_encoded_bytes();
                self.text.splice(start..end, found.iter().copied());
            }
        }

        EnvVarValue::new(os_string(self.text)?).map_err(|_| DotenvProblem::NulByte)
    }
}

/// The `NAME` of a `${NAME}` that `text` starts with.
fn reference_name(text: &[u8]) -> Option<&str> {
    let text = text.strip_prefix(b"${")?;
    // Stops at `$` too, so a long row of unclosed `${` is not searched to its end for each one.
    let length = text.iter().position(|byte| matches!(byte, b'}' | b'$'))?;
    if text[length] == b'$' {
        return None;
    }

    std::str::from_utf8(&text[..length]).ok()
}

/// PHP's `ctype_space`.
fn is_space(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0B
}

fn is_space_char(character: char) -> bool {
    u8::try_from(character).is_ok_and(is_space)
}

#[cfg(unix)]
fn os_string(bytes: Vec<u8>) -> Result<OsString, DotenvProblem> {
    use std::os::unix::ffi::OsStringExt;

    Ok(OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn os_string(bytes: Vec<u8>) -> Result<OsString, DotenvProblem> {
    String::from_utf8(bytes)
        .map(OsString::from)
        .map_err(|_| DotenvProblem::NotUtf8)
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
    #[error("required environment file does not exist: {}", dunce::simplified(path).display())]
    RequiredFileMissing {
        /// Path to the missing `.env` file.
        path: PathBuf,
    },
    /// A `.env` file existed (or could not be queried) and failed to read.
    #[error("failed to read environment file {}: {source}", dunce::simplified(path).display())]
    ReadFile {
        /// Path to the unreadable `.env` file.
        path: PathBuf,
        /// The underlying I/O error.
        // `r#` keeps thiserror from returning it from `source()`.
        r#source: io::Error,
    },
    /// A line of a `.env` file has no valid variable name.
    #[error(
        "{} (line {line}): expected NAME=value, where NAME uses only letters, digits, '_', and '.'",
        dunce::simplified(path).display()
    )]
    InvalidDotenvName {
        /// Path to the `.env` file.
        path: PathBuf,
        /// One-based line number.
        line: u32,
    },
    /// A value in a `.env` file cannot be read.
    ///
    /// The message leaves the name out, because a line of an unquoted secret
    /// that contains `=` reads as a name too.
    #[error("{} (line {line}): {problem}", dunce::simplified(path).display())]
    InvalidDotenvValue {
        /// Path to the `.env` file.
        path: PathBuf,
        /// One-based line number the assignment starts on.
        line: u32,
        /// The variable's name.
        key: EnvVarKey,
        /// Why its value cannot be read.
        problem: DotenvProblem,
    },
}

/// Why a value in a `.env` file cannot be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum DotenvProblem {
    /// A value without quotes contains a space.
    #[error("the value has a space and needs quotes")]
    SpaceWithoutQuotes,
    /// Something other than a comment follows the closing quote.
    #[error("the value has text after its closing quote")]
    TextAfterQuote,
    /// The file ends before the closing quote.
    #[error("the value has no closing quote")]
    MissingQuote,
    /// A backslash in double quotes is followed by a character that needs none.
    #[error(
        r"the value has an unknown escape sequence in double quotes; write \\, or use single quotes"
    )]
    UnknownEscape,
    /// The value contains an embedded NUL (`\0`) byte.
    #[error("the value has a NUL byte")]
    NulByte,
    /// The value is not valid UTF-8, which environment variables on Windows
    /// must be.
    #[error("the value is not UTF-8")]
    NotUtf8,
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
            Self::InvalidDotenvName { path, line } => formatter
                .debug_struct("InvalidDotenvName")
                .field("path", path)
                .field("line", line)
                .finish(),
            Self::InvalidDotenvValue {
                path,
                line,
                key: _,
                problem,
            } => formatter
                .debug_struct("InvalidDotenvValue")
                .field("path", path)
                .field("line", line)
                .field("problem", problem)
                .finish(),
        }
    }
}
