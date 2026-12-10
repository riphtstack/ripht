use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// An immutable, OS-native environment assembled from caller-ordered layers.
#[derive(Clone, Default)]
pub struct Environment {
    data: Arc<EnvironmentData>,
}

#[derive(Default)]
struct EnvironmentData {
    sources: Vec<EnvironmentSource>,
    assignments: Vec<EnvironmentEntry>,
    entries: BTreeMap<EnvironmentKey, EnvironmentEntry>,
    history: BTreeMap<EnvironmentKey, Vec<EnvironmentEntry>>,
    issues: Vec<EnvironmentIssue>,
}

impl Environment {
    /// Builds an environment from caller-ordered layers.
    pub fn builder() -> EnvironmentBuilder {
        EnvironmentBuilder::default()
    }

    /// Returns a UTF-8 value, distinguishing absent and non-UTF-8 values.
    pub fn var(&self, key: &str) -> Result<&str, VarError> {
        self.var_os(key)
            .ok_or(VarError::NotPresent)?
            .to_str()
            .ok_or(VarError::NotUnicode)
    }

    /// Returns the OS-native value for a name.
    pub fn var_os(&self, key: &str) -> Option<&OsStr> {
        self.get(OsStr::new(key))
            .map(|entry| entry.value().as_os_str())
    }

    /// Returns the source of the effective assignment without its value.
    pub fn source_of(&self, key: &str) -> Option<EnvironmentSourceSite<'_>> {
        self.get(OsStr::new(key))
            .map(|entry| EnvironmentSourceSite {
                source: entry.source(),
                line: entry.line(),
            })
    }

    /// Returns the sources in the order the builder applied them.
    pub fn sources(&self) -> &[EnvironmentSource] {
        &self.data.sources
    }

    /// Returns the effective environment entries in key order.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &EnvironmentEntry> {
        self.data.entries.values()
    }

    /// Returns the effective entry for `key`.
    pub fn get(&self, key: &OsStr) -> Option<&EnvironmentEntry> {
        self.data
            .entries
            .iter()
            .find(|(candidate, _)| compare_key_bytes(candidate.as_os_str(), key).is_eq())
            .map(|(_, entry)| entry)
    }

    /// Returns every assignment for `key` in resolution order.
    pub fn history(&self, key: &OsStr) -> &[EnvironmentEntry] {
        self.data
            .history
            .iter()
            .find(|(candidate, _)| compare_key_bytes(candidate.as_os_str(), key).is_eq())
            .map_or(&[], |(_, entries)| entries.as_slice())
    }

    /// Returns every key and its complete assignment history.
    pub fn histories(
        &self,
    ) -> impl ExactSizeIterator<Item = (&EnvironmentKey, &[EnvironmentEntry])> {
        self.data
            .history
            .iter()
            .map(|(key, entries)| (key, entries.as_slice()))
    }

    /// Returns diagnostics recorded while parsing environment sources.
    pub fn issues(&self) -> &[EnvironmentIssue] {
        &self.data.issues
    }

    /// Borrows the effective entries selected by `selection`.
    pub fn select(&self, selection: &EnvironmentSelection) -> EnvironmentView<'_> {
        let entries = self
            .data
            .entries
            .values()
            .filter(|entry| selection.matches(entry.key()))
            .collect();

        EnvironmentView { entries }
    }
}

impl fmt::Debug for Environment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Environment")
            .field("sources", &self.data.sources)
            .field("entry_count", &self.data.entries.len())
            .field("issue_count", &self.data.issues.len())
            .finish()
    }
}

/// An environment value that could not be read as UTF-8.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VarError {
    /// The environment has no assignment for the requested name.
    #[error("environment variable is not set")]
    NotPresent,
    /// The value cannot be represented as UTF-8.
    #[error("environment variable is not UTF-8")]
    NotUnicode,
}

/// The name and location of an environment assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EnvironmentSourceSite<'a> {
    source: &'a EnvironmentSource,
    line: Option<u32>,
}

impl<'a> EnvironmentSourceSite<'a> {
    /// Returns the source that supplied the assignment.
    pub fn source(&self) -> &'a EnvironmentSource {
        self.source
    }

    /// Returns the one-based line for a dotenv assignment.
    pub fn line(&self) -> Option<u32> {
        self.line
    }
}

impl fmt::Display for EnvironmentSourceSite<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.source.name())?;
        if let Some(line) = self.line {
            write!(f, " line {line}")?;
        }
        Ok(())
    }
}

/// A validated environment name.
#[derive(Clone)]
pub struct EnvironmentKey(OsString);

impl EnvironmentKey {
    /// Validates an OS-native environment name.
    pub fn new(key: impl Into<OsString>) -> Result<Self, EnvironmentInputError> {
        let key = key.into();
        let bytes = key.as_encoded_bytes();

        if bytes.is_empty() {
            return Err(EnvironmentInputError::EmptyKey);
        }
        if bytes.contains(&b'=') {
            return Err(EnvironmentInputError::KeyContainsEquals { key });
        }
        if bytes.contains(&0) {
            return Err(EnvironmentInputError::KeyContainsNul { key });
        }

        Ok(Self(key))
    }

    /// Returns the validated OS-native name.
    pub fn as_os_str(&self) -> &OsStr {
        &self.0
    }
}

impl PartialEq for EnvironmentKey {
    fn eq(&self, other: &Self) -> bool {
        compare_key_bytes(self.as_os_str(), other.as_os_str()).is_eq()
    }
}

impl Eq for EnvironmentKey {}

impl PartialOrd for EnvironmentKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for EnvironmentKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        compare_key_bytes(self.as_os_str(), other.as_os_str())
    }
}

impl AsRef<OsStr> for EnvironmentKey {
    fn as_ref(&self) -> &OsStr {
        self.as_os_str()
    }
}

impl fmt::Debug for EnvironmentKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// An OS-native environment value whose debug form never reveals its bytes.
#[derive(Clone, Eq, PartialEq)]
pub struct EnvironmentValue(OsString);

impl EnvironmentValue {
    /// Validates an OS-native environment value.
    pub fn new(value: impl Into<OsString>) -> Result<Self, EnvironmentInputError> {
        let value = value.into();

        if value.as_encoded_bytes().contains(&0) {
            return Err(EnvironmentInputError::ValueContainsNul);
        }

        Ok(Self(value))
    }

    /// Returns the OS-native value.
    pub fn as_os_str(&self) -> &OsStr {
        &self.0
    }
}

impl AsRef<OsStr> for EnvironmentValue {
    fn as_ref(&self) -> &OsStr {
        self.as_os_str()
    }
}

impl fmt::Debug for EnvironmentValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EnvironmentValue(<redacted>)")
    }
}

/// One environment source supplied by the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvironmentSource {
    name: String,
    path: Option<PathBuf>,
}

impl EnvironmentSource {
    /// Creates a named in-memory source.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            path: None,
        }
    }

    /// Creates a named file source.
    pub fn file(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            path: Some(path.into()),
        }
    }

    /// Returns the caller-owned source name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the source path when this source represents a file.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl From<&str> for EnvironmentSource {
    fn from(name: &str) -> Self {
        Self::named(name)
    }
}

impl From<String> for EnvironmentSource {
    fn from(name: String) -> Self {
        Self::named(name)
    }
}

/// The first input error encountered while building an environment.
#[derive(Debug, thiserror::Error)]
#[error("environment source {name}: {error}", name = .site.name())]
pub struct EnvironmentBuildError {
    site: EnvironmentSource,
    #[source]
    error: EnvironmentInputError,
}

impl EnvironmentBuildError {
    /// Returns the layer that failed.
    pub fn site(&self) -> &EnvironmentSource {
        &self.site
    }

    /// Returns the input error from the layer.
    pub fn input_error(&self) -> &EnvironmentInputError {
        &self.error
    }
}

/// One effective or historical environment assignment.
#[derive(Clone, Eq, PartialEq)]
pub struct EnvironmentEntry {
    key: EnvironmentKey,
    value: EnvironmentValue,
    source: EnvironmentSource,
    line: Option<u32>,
}

impl EnvironmentEntry {
    /// Returns the assignment name.
    pub fn key(&self) -> &EnvironmentKey {
        &self.key
    }

    /// Returns the assignment value.
    pub fn value(&self) -> &EnvironmentValue {
        &self.value
    }

    /// Returns the source that supplied this assignment.
    pub fn source(&self) -> &EnvironmentSource {
        &self.source
    }

    /// Returns the one-based source line for a dotenv assignment.
    pub fn line(&self) -> Option<u32> {
        self.line
    }
}

impl fmt::Debug for EnvironmentEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvironmentEntry")
            .field("key", &self.key)
            .field("value", &"<redacted>")
            .field("source", &self.source)
            .field("line", &self.line)
            .finish()
    }
}

/// Severity attached to an environment diagnostic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvironmentIssueSeverity {
    /// The source was accepted with a warning.
    Warning,
    /// Part of the source could not be accepted.
    Error,
}

/// Stable categories for environment diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EnvironmentIssueKind {
    /// A dotenv file starts with a UTF-8 byte-order mark.
    BomPrefix,
    /// A dotenv line uses CRLF line endings.
    CrlfLineEnding,
    /// A dotenv line is not `KEY=value`.
    MalformedLine,
    /// A dotenv name does not use the portable ASCII key grammar.
    MalformedKey,
    /// A dotenv file assigns the same name more than once.
    DuplicateKey,
    /// A UTF-8 dotenv value contains trailing Unicode whitespace, or an
    /// opaque value contains trailing ASCII whitespace.
    TrailingWhitespace,
    /// A dotenv value is empty after trimming.
    EmptyValue,
    /// A dotenv value is surrounded by matching ASCII quotes.
    QuotedValue,
    /// A dotenv value contains typographic quote characters.
    SmartQuotes,
    /// A dotenv value resembles a boolean but remains a string.
    StringBoolean,
    /// A caller-owned diagnostic category.
    Custom(String),
}

impl EnvironmentIssueKind {
    /// Returns the stable machine-readable diagnostic code.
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

/// One value-free environment diagnostic.
#[derive(Clone, Eq, PartialEq)]
pub struct EnvironmentIssue {
    severity: EnvironmentIssueSeverity,
    kind: EnvironmentIssueKind,
    message: String,
    key: Option<EnvironmentKey>,
    source: Option<EnvironmentSource>,
    line: Option<u32>,
}

impl EnvironmentIssue {
    /// Creates a caller-owned diagnostic without an environment value.
    pub fn new(
        severity: EnvironmentIssueSeverity,
        kind: EnvironmentIssueKind,
        message: impl Into<String>,
        key: Option<EnvironmentKey>,
        source: Option<EnvironmentSource>,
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

    /// Returns the diagnostic severity.
    pub fn severity(&self) -> EnvironmentIssueSeverity {
        self.severity
    }

    /// Returns the diagnostic category.
    pub fn kind(&self) -> &EnvironmentIssueKind {
        &self.kind
    }

    /// Returns the diagnostic text.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the affected name when one is available.
    pub fn key(&self) -> Option<&EnvironmentKey> {
        self.key.as_ref()
    }

    /// Returns the affected source when one is available.
    pub fn source(&self) -> Option<&EnvironmentSource> {
        self.source.as_ref()
    }

    /// Returns the one-based source line when one is available.
    pub fn line(&self) -> Option<u32> {
        self.line
    }
}

impl fmt::Debug for EnvironmentIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvironmentIssue")
            .field("severity", &self.severity)
            .field("kind", &self.kind)
            .field("key", &self.key)
            .field("source", &self.source)
            .field("line", &self.line)
            .finish()
    }
}

/// Duplicate-key behavior within one dotenv file.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DuplicateKeyPolicy {
    /// Record a warning and keep the later assignment.
    #[default]
    Warning,
    /// Record an error and keep the later assignment.
    Error,
    /// Keep the later assignment without recording a diagnostic.
    Silent,
}

/// A required or optional dotenv input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DotenvFile {
    source: EnvironmentSource,
    required: bool,
}

impl DotenvFile {
    /// Creates an optional dotenv input.
    pub fn optional(source: EnvironmentSource, path: impl Into<PathBuf>) -> Self {
        Self {
            source: EnvironmentSource::file(source.name, path),
            required: false,
        }
    }

    /// Creates a required dotenv input.
    pub fn required(source: EnvironmentSource, path: impl Into<PathBuf>) -> Self {
        Self {
            source: EnvironmentSource::file(source.name, path),
            required: true,
        }
    }

    /// Returns the file source.
    pub fn source(&self) -> &EnvironmentSource {
        &self.source
    }

    /// Returns whether the file must exist.
    pub fn is_required(&self) -> bool {
        self.required
    }
}

/// Builds an immutable environment from explicitly ordered sources.
#[derive(Default)]
pub struct EnvironmentBuilder {
    error: Option<EnvironmentBuildError>,
    duplicate_keys: DuplicateKeyPolicy,
    sources: Vec<EnvironmentSource>,
    assignments: Vec<EnvironmentEntry>,
    entries: BTreeMap<EnvironmentKey, EnvironmentEntry>,
    history: BTreeMap<EnvironmentKey, Vec<EnvironmentEntry>>,
    issues: Vec<EnvironmentIssue>,
}

impl fmt::Debug for EnvironmentBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvironmentBuilder")
            .field("duplicate_keys", &self.duplicate_keys)
            .field("sources", &self.sources)
            .field("assignment_count", &self.assignments.len())
            .field("issue_count", &self.issues.len())
            .finish()
    }
}

impl EnvironmentBuilder {
    /// Selects the duplicate-key behavior for later dotenv inputs.
    pub fn duplicate_keys(mut self, policy: DuplicateKeyPolicy) -> Self {
        self.duplicate_keys = policy;
        self
    }

    /// Adds one named layer. Later layers replace earlier effective values.
    pub fn values<I, K, V>(mut self, source: impl Into<EnvironmentSource>, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        if self.error.is_none() {
            let site = source.into();
            if let Err(error) = self.insert_values(&site, values) {
                self.error = Some(EnvironmentBuildError { site, error });
            }
        }
        self
    }

    fn insert_values<I, K, V>(
        &mut self,
        source: &EnvironmentSource,
        values: I,
    ) -> Result<(), EnvironmentInputError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        let entries = values
            .into_iter()
            .map(|(key, value)| {
                Ok(EnvironmentEntry {
                    key: EnvironmentKey::new(key)?,
                    value: EnvironmentValue::new(value)?,
                    source: source.clone(),
                    line: None,
                })
            })
            .collect::<Result<Vec<_>, EnvironmentInputError>>()?;

        self.sources.push(source.clone());
        self.extend_entries(entries);

        Ok(())
    }

    /// Adds a dotenv file when it exists.
    pub fn dotenv(self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        self.dotenv_file(DotenvFile::optional(
            EnvironmentSource::named(path.display().to_string()),
            path,
        ))
    }

    /// Adds a dotenv file and reports an error if it is missing.
    pub fn dotenv_required(self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        self.dotenv_file(DotenvFile::required(
            EnvironmentSource::named(path.display().to_string()),
            path,
        ))
    }

    /// Adds a dotenv file with a caller-supplied source name and policy.
    pub fn dotenv_file(mut self, file: DotenvFile) -> Self {
        if self.error.is_none()
            && let Err(error) = self.insert_dotenv(&file)
        {
            self.error = Some(EnvironmentBuildError {
                site: file.source,
                error,
            });
        }
        self
    }

    fn insert_dotenv(&mut self, file: &DotenvFile) -> Result<(), EnvironmentInputError> {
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
                return Err(EnvironmentInputError::RequiredFileMissing {
                    path: file.source.path.clone().expect("dotenv path"),
                });
            }
            Err(source) => {
                return Err(EnvironmentInputError::ReadFile {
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

    /// Appends a previously built environment with its source history.
    pub fn environment(mut self, environment: &Environment) -> Self {
        self.sources
            .extend(environment.data.sources.iter().cloned());
        self.issues.extend(environment.data.issues.iter().cloned());
        self.extend_entries(environment.data.assignments.iter().cloned());

        self
    }

    /// Adds a caller-owned diagnostic.
    pub fn issue(mut self, issue: EnvironmentIssue) -> Self {
        self.issues.push(issue);
        self
    }

    /// Finishes the environment or returns the first input error.
    pub fn build(self) -> Result<Environment, EnvironmentBuildError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(Environment {
            data: Arc::new(EnvironmentData {
                sources: self.sources,
                assignments: self.assignments,
                entries: self.entries,
                history: self.history,
                issues: self.issues,
            }),
        })
    }

    fn extend_entries(&mut self, entries: impl IntoIterator<Item = EnvironmentEntry>) {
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
    entries: Vec<EnvironmentEntry>,
    issues: Vec<EnvironmentIssue>,
}

fn parse_dotenv(
    bytes: &[u8],
    source: &EnvironmentSource,
    duplicate_keys: DuplicateKeyPolicy,
) -> Result<ParsedDotenv, EnvironmentInputError> {
    let mut entries = Vec::new();
    let mut issues = Vec::new();
    let mut seen = BTreeSet::new();

    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        issues.push(issue(
            EnvironmentIssueSeverity::Warning,
            EnvironmentIssueKind::BomPrefix,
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
                EnvironmentIssueSeverity::Warning,
                EnvironmentIssueKind::CrlfLineEnding,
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
                EnvironmentIssueSeverity::Error,
                EnvironmentIssueKind::MalformedLine,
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
                EnvironmentIssueSeverity::Error,
                EnvironmentIssueKind::MalformedKey,
                "line contains an invalid environment name",
                os_string(key_bytes)
                    .ok()
                    .and_then(|key| EnvironmentKey::new(key).ok()),
                source,
                Some(line_number),
            ));

            continue;
        }

        let key = EnvironmentKey::new(os_string(key_bytes)?)?;
        if !seen.insert(key.clone()) {
            let severity = match duplicate_keys {
                DuplicateKeyPolicy::Warning => Some(EnvironmentIssueSeverity::Warning),
                DuplicateKeyPolicy::Error => Some(EnvironmentIssueSeverity::Error),
                DuplicateKeyPolicy::Silent => None,
            };

            if let Some(severity) = severity {
                issues.push(issue(
                    severity,
                    EnvironmentIssueKind::DuplicateKey,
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
                EnvironmentIssueSeverity::Warning,
                EnvironmentIssueKind::TrailingWhitespace,
                "environment value has trailing whitespace",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if trimmed.is_empty() {
            issues.push(issue(
                EnvironmentIssueSeverity::Warning,
                EnvironmentIssueKind::EmptyValue,
                "environment value is empty",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if quoted(trimmed) {
            issues.push(issue(
                EnvironmentIssueSeverity::Warning,
                EnvironmentIssueKind::QuotedValue,
                "environment value is quoted",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if std::str::from_utf8(trimmed).is_ok_and(|value| value.contains(['“', '”', '‘', '’']))
        {
            issues.push(issue(
                EnvironmentIssueSeverity::Warning,
                EnvironmentIssueKind::SmartQuotes,
                "environment value uses smart quotes",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }
        if matches!(trimmed, b"true" | b"false" | b"TRUE" | b"FALSE") {
            issues.push(issue(
                EnvironmentIssueSeverity::Warning,
                EnvironmentIssueKind::StringBoolean,
                "environment value looks like a string boolean",
                Some(key.clone()),
                source,
                Some(line_number),
            ));
        }

        entries.push(EnvironmentEntry {
            key,
            value: EnvironmentValue::new(os_string(strip_quotes(trimmed))?)?,
            source: source.clone(),
            line: Some(line_number),
        });
    }

    Ok(ParsedDotenv { entries, issues })
}

fn issue(
    severity: EnvironmentIssueSeverity,
    kind: EnvironmentIssueKind,
    message: &str,
    key: Option<EnvironmentKey>,
    source: &EnvironmentSource,
    line: Option<u32>,
) -> EnvironmentIssue {
    EnvironmentIssue::new(severity, kind, message, key, Some(source.clone()), line)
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
fn os_string(bytes: &[u8]) -> Result<OsString, EnvironmentInputError> {
    use std::os::unix::ffi::OsStringExt;

    Ok(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn os_string(bytes: &[u8]) -> Result<OsString, EnvironmentInputError> {
    String::from_utf8(bytes.to_vec())
        .map(OsString::from)
        .map_err(|_| EnvironmentInputError::InvalidFileEncoding)
}

/// One validated exact or prefix selection rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvironmentPattern {
    kind: EnvironmentPatternKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum EnvironmentPatternKind {
    Exact(EnvironmentKey),
    Prefix(OsString),
}

impl EnvironmentPattern {
    /// Creates an exact-name rule.
    pub fn exact(key: impl Into<OsString>) -> Result<Self, EnvironmentInputError> {
        EnvironmentKey::new(key).map(|key| Self {
            kind: EnvironmentPatternKind::Exact(key),
        })
    }

    /// Creates a nonempty OS-native prefix rule.
    pub fn prefix(prefix: impl Into<OsString>) -> Result<Self, EnvironmentInputError> {
        let prefix = prefix.into();
        let bytes = prefix.as_encoded_bytes();

        if bytes.is_empty() || bytes.contains(&b'=') || bytes.contains(&0) {
            return Err(EnvironmentInputError::InvalidPattern { pattern: prefix });
        }

        Ok(Self {
            kind: EnvironmentPatternKind::Prefix(prefix),
        })
    }

    fn matches(&self, key: &EnvironmentKey) -> bool {
        match &self.kind {
            EnvironmentPatternKind::Exact(expected) => expected == key,
            EnvironmentPatternKind::Prefix(prefix) => key_has_prefix(key.as_os_str(), prefix),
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

/// A caller-owned set of environment names to expose.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvironmentSelection {
    all: bool,
    patterns: Vec<EnvironmentPattern>,
}

impl EnvironmentSelection {
    /// Selects every effective entry.
    pub fn all() -> Self {
        Self {
            all: true,
            patterns: Vec::new(),
        }
    }

    /// Starts an empty selection.
    pub fn none() -> Self {
        Self {
            all: false,
            patterns: Vec::new(),
        }
    }

    /// Adds one exact or prefix rule.
    pub fn include(mut self, pattern: EnvironmentPattern) -> Self {
        self.patterns.push(pattern);
        self
    }

    fn matches(&self, key: &EnvironmentKey) -> bool {
        self.all || self.patterns.iter().any(|pattern| pattern.matches(key))
    }
}

/// A borrowed projection of an immutable environment.
pub struct EnvironmentView<'environment> {
    entries: Vec<&'environment EnvironmentEntry>,
}

impl<'environment> EnvironmentView<'environment> {
    /// Returns selected entries in key order.
    pub fn entries(&self) -> &[&'environment EnvironmentEntry] {
        &self.entries
    }

    /// Iterates over borrowed OS-native name and value pairs.
    pub fn iter(
        &self,
    ) -> impl ExactSizeIterator<Item = (&'environment OsStr, &'environment OsStr)> {
        self.entries
            .iter()
            .map(|entry| (entry.key().as_os_str(), entry.value().as_os_str()))
    }

    /// Replaces the complete environment of a child command.
    pub fn replace_command(&self, command: &mut Command) {
        command.env_clear();
        command.envs(self.iter());
    }

    /// Overlays selected entries on a child command's current environment.
    pub fn overlay_command(&self, command: &mut Command) {
        command.envs(self.iter());
    }
}

impl fmt::Debug for EnvironmentView<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvironmentView")
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

/// Invalid caller input or a required dotenv read failure.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum EnvironmentInputError {
    /// An environment name was empty.
    #[error("environment name is empty")]
    EmptyKey,
    /// An environment name contained `=`.
    #[error("environment name contains '='")]
    KeyContainsEquals {
        /// The invalid name.
        key: OsString,
    },
    /// An environment name contained a NUL byte.
    #[error("environment name contains a NUL byte")]
    KeyContainsNul {
        /// The invalid name.
        key: OsString,
    },
    /// An environment value contained a NUL byte.
    #[error("environment value contains a NUL byte")]
    ValueContainsNul,
    /// A selection prefix was empty or contained an invalid byte.
    #[error("invalid environment selection pattern")]
    InvalidPattern {
        /// The invalid pattern.
        pattern: OsString,
    },
    /// A required dotenv file did not exist.
    #[error("required environment file does not exist: {path}")]
    RequiredFileMissing {
        /// The missing path.
        path: PathBuf,
    },
    /// A dotenv file could not be read.
    #[error("failed to read environment file {path}: {source}")]
    ReadFile {
        /// The unreadable path.
        path: PathBuf,
        /// The filesystem failure.
        #[source]
        source: io::Error,
    },
    /// A dotenv file was not valid UTF-8 on a platform without Unix bytes.
    #[cfg(not(unix))]
    #[error("environment file is not valid UTF-8 on this platform")]
    InvalidFileEncoding,
}

impl fmt::Debug for EnvironmentInputError {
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
