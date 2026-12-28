//! Plain-language CLI error formatting for stderr, logs, and `--json` output.
//!
//! Translates internal Ripht library errors (`ConfigError`, `PhpBuildError`,
//! `BuildStoreError`, etc.), clap usage errors, and external tool diagnostics
//! (OS, PHP, static-php-cli, Composer, Cargo) into stable error codes, clear
//! developer-facing messages, optional `next:` commands, and debug detail
//! (shown when `RIPHT_DEBUG=1`).

use std::borrow::Cow;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};

use clap::CommandFactory;
use clap::error::{ContextKind, ErrorKind};
use serde::Serialize;

use ripht::PhpBuildError;
#[cfg(unix)]
use ripht::advanced::build::BuildTreeError;
use ripht::advanced::build::{BuildPublicationStoreError, BuildStoreError, PhpRelease};
use ripht::config::{ConfigError, ConfigKey};

use crate::Cli;

#[cfg(test)]
const LIBRARY_CODES: &[&[&str]] = &[
    ConfigError::ALL_CODES,
    PhpBuildError::ALL_CODES,
    BuildStoreError::<PhpBuildError>::ALL_CODES,
    #[cfg(unix)]
    BuildTreeError::ALL_CODES,
    BuildPublicationStoreError::ALL_CODES,
];

fn catalog_message(code: &str) -> Option<&'static str> {
    Some(match code {
        "config_directory_unavailable" => "Ripht couldn't open the working directory.",
        "config_file_unreadable" => "Ripht couldn't read the project settings.",
        "config_toml_invalid" => "The project settings contain invalid TOML.",
        "config_key_unknown" => "The project settings contain an unknown setting.",
        "config_section_invalid" => "A section of the project settings has the wrong format.",
        "config_value_invalid" => "A project setting has an invalid value.",
        "config_environment_duplicate" => "An environment setting was supplied twice.",
        "config_front_controller_outside_public" => {
            "The PHP entry script must be inside the public directory."
        }
        "config_php_ini_not_string" => "Each [php.ini] value in the project settings is a string.",
        "build_file_unavailable" => "A file needed by the PHP build is missing or unreadable.",
        "build_manifest_invalid" => "The PHP build information is missing or invalid.",
        "build_identity_mismatch" | "build_tree_invalid" => {
            "The PHP build files have changed or cannot be verified."
        }
        "build_licenses_invalid" | "license_invalid" => {
            "The PHP build is missing valid license information."
        }
        "build_link_plan_invalid" | "prefix_invalid" => {
            "The files needed to link PHP are missing or invalid."
        }
        "build_from_older_ripht" => "This PHP build was made by an older Ripht.",
        "build_from_newer_ripht" => "This PHP build was made by a newer Ripht.",
        "build_artifact_invalid" => "The PHP build contains a file Ripht can't use.",
        "build_lease_failed" => "Ripht couldn't keep the PHP build open.",
        "build_changed" => "The PHP build changed while Ripht was opening it.",
        "build_target_mismatch" => {
            "This PHP build is for a different operating system or processor."
        }
        "build_host_unsupported" | "store_unsupported" => "Ripht can't use this PHP build here.",
        "build_php_unsupported" => "This PHP build uses an unsupported PHP configuration.",
        "build_worker_failed" | "worker_invalid" => {
            "The executable for this PHP build could not start."
        }
        "build_is_default" => "Choose another default PHP build before removing this one.",
        "build_name_reserved" => "Use a full PHP version or a custom name.",
        "build_name_taken" => "That PHP build name is already in use.",
        "build_name_version_mismatch" => "The build name and the PHP version must agree.",
        "build_not_found" => "The requested PHP build is missing.",
        "current_unusable" => "No PHP build is ready to use.",
        "build_invalid" => "Ripht couldn't validate the PHP build.",
        "build_not_ready" => "This PHP build is still being prepared or is incomplete.",
        "selector_ambiguous" => "More than one PHP build matches that value.",
        "selector_invalid" => "Enter a PHP version or a valid build name.",
        "store_busy" => "This PHP build is in use. Try again after it has been released.",
        "store_failed" => "Ripht couldn't read or save your PHP builds.",
        "recipe_invalid" => "The PHP build settings are invalid.",
        "build_failed" => "Ripht couldn't finish building PHP.",
        _ => return None,
    })
}

fn library_code(error: &(dyn Error + 'static)) -> Option<&'static str> {
    if let Some(error) = error.downcast_ref::<ConfigError>() {
        return Some(error.code());
    }

    if let Some(error) = error.downcast_ref::<PhpBuildError>() {
        return Some(error.code());
    }
    if let Some(error) = error.downcast_ref::<BuildStoreError<PhpBuildError>>() {
        return Some(error.code());
    }
    #[cfg(unix)]
    if let Some(error) = error.downcast_ref::<BuildTreeError>() {
        return Some(error.code());
    }
    if let Some(error) = error.downcast_ref::<BuildPublicationStoreError>() {
        return Some(error.code());
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    Ripht,
    Os,
    #[allow(
        dead_code,
        reason = "PHP diagnostic source in the CLI response contract"
    )]
    Php,
    #[allow(
        dead_code,
        reason = "static-php-cli diagnostic source in the CLI response contract"
    )]
    Spc,
    #[allow(
        dead_code,
        reason = "Composer diagnostic source in the CLI response contract"
    )]
    Composer,
    #[allow(
        dead_code,
        reason = "Cargo diagnostic source in the CLI response contract"
    )]
    Cargo,
    Git,
}

impl Source {
    fn tag(self) -> &'static str {
        match self {
            Self::Ripht => "ripht",
            Self::Os => "os",
            Self::Php => "php",
            Self::Spc => "spc",
            Self::Composer => "composer",
            Self::Cargo => "cargo",
            Self::Git => "git",
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(transparent)]
struct NextCommand(Vec<String>);

impl NextCommand {
    fn shell_text(&self) -> String {
        self.0
            .iter()
            .map(|arg| shell_argument(arg))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn help(arguments: &[OsString]) -> Self {
        let mut command = vec!["ripht".to_owned()];
        if let Ok(matches) = Cli::command()
            .ignore_errors(true)
            .try_get_matches_from(arguments)
        {
            let mut current = &matches;
            while let Some((name, matches)) = current.subcommand() {
                command.push(name.to_owned());
                current = matches;
            }
        }
        command.push("--help".to_owned());
        Self(command)
    }
}

#[derive(Debug)]
pub(crate) struct Problem {
    code: &'static str,
    source: Source,
    what: Cow<'static, str>,
    why: Option<String>,
    next: Option<NextCommand>,
    detail: Option<String>,
    debug_detail: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct JsonProblem<'a> {
    pub(crate) code: &'static str,
    source: Source,
    pub(crate) message: Cow<'a, str>,
    phase: Option<&'static str>,
    next: Option<&'a NextCommand>,
    detail: Option<&'a str>,
}

impl JsonProblem<'_> {
    pub(crate) fn phase(mut self, phase: Option<&'static str>) -> Self {
        self.phase = phase;
        self
    }
}

impl JsonProblem<'static> {
    pub(crate) fn reported(
        code: &'static str,
        message: impl Into<Cow<'static, str>>,
        phase: Option<&'static str>,
    ) -> Self {
        Self {
            code,
            source: Source::Ripht,
            message: message.into(),
            phase,
            next: None,
            detail: None,
        }
    }
}

impl Problem {
    pub(crate) fn reported(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code,
            source: Source::Ripht,
            what: message.into(),
            why: None,
            next: None,
            detail: None,
            debug_detail: None,
        }
    }

    pub(crate) fn usage(error: &clap::Error, arguments: &[OsString]) -> Self {
        let (what, context) = match error.kind() {
            ErrorKind::UnknownArgument => ("unexpected argument", Some(ContextKind::InvalidArg)),
            ErrorKind::InvalidSubcommand => {
                ("unknown command", Some(ContextKind::InvalidSubcommand))
            }
            ErrorKind::MissingRequiredArgument => (
                "required arguments are missing",
                Some(ContextKind::InvalidArg),
            ),
            ErrorKind::MissingSubcommand => ("choose a command", None),
            ErrorKind::InvalidValue | ErrorKind::ValueValidation => {
                ("invalid value", Some(ContextKind::InvalidArg))
            }
            ErrorKind::ArgumentConflict => (
                "arguments cannot be used together",
                Some(ContextKind::InvalidArg),
            ),
            ErrorKind::TooManyValues | ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues => {
                (
                    "incorrect number of values for",
                    Some(ContextKind::InvalidArg),
                )
            }
            _ => ("check the command and its arguments", None),
        };
        let context_text = |kind| error.get(kind).map(|value| value.to_string());
        let mut why = context
            .and_then(context_text)
            .map(|arg| format!("'{}'", arg.escape_default()))
            .unwrap_or_default();

        if let Some(invalid) = context_text(ContextKind::InvalidValue) {
            why = format!("'{}' for {why}", invalid.escape_default());
            if let Some(valid) =
                context_text(ContextKind::ValidValue).filter(|values| !values.is_empty())
            {
                why.push_str(&format!(" (expected one of: {})", valid.escape_default()));
            } else if let Some(reason) = error.source() {
                why.push_str(&format!(" ({})", reason.to_string().escape_default()));
            }
        }
        if let Some(suggestion) = context_text(ContextKind::SuggestedSubcommand)
            .or_else(|| context_text(ContextKind::SuggestedArg))
            .filter(|suggestion| !suggestion.is_empty())
        {
            why.push_str(&format!(
                ". Did you mean '{}'?",
                suggestion.escape_default()
            ));
        }

        let mut problem = Self::reported("usage_invalid", what);
        problem.why = (!why.is_empty()).then_some(why);
        problem.next = Some(NextCommand::help(arguments));
        problem.debug_detail = Some(error.render().to_string());
        problem
    }

    pub(crate) fn from_os(
        code: &'static str,
        message: &'static str,
        error: &io::Error,
    ) -> Box<Self> {
        let mut problem = Self::reported(code, message);
        problem.source = Source::Os;
        problem.detail = Some(error.to_string());
        Box::new(problem)
    }

    pub(crate) fn with_debug(
        code: &'static str,
        message: &'static str,
        error: &dyn Error,
    ) -> Box<Self> {
        let mut problem = Self::reported(code, message);
        problem.debug_detail = Some(error.to_string());
        Box::new(problem)
    }

    pub(crate) fn startup(error: &(dyn Error + 'static)) -> Self {
        let mut problem = Self::reported("php_startup_failed", "Ripht couldn't start PHP.");
        if let Some(error) = error.downcast_ref::<io::Error>() {
            problem.source = Source::Os;
            problem.detail = Some(error.to_string());
        } else {
            problem.debug_detail = Some(error.to_string());
        }
        problem
    }

    pub(crate) fn from_library(error: &(dyn Error + 'static)) -> Option<Self> {
        let code = library_code(error)?;
        let mut problem = Self::reported(code, catalog_message(code)?).debug(error);
        if let Some(error) = error.downcast_ref::<ConfigError>() {
            problem = config_problem(error, problem);
        }
        if let Some(error) = error.downcast_ref::<BuildStoreError<PhpBuildError>>() {
            problem = Self::store(error);
        }
        #[cfg(unix)]
        if let Some(BuildTreeError::Licenses(source)) = error.downcast_ref::<BuildTreeError>() {
            problem = problem.external(Source::Ripht, source);
        }
        if let Some(bundle) = error.downcast_ref::<PhpBuildError>() {
            match bundle {
                PhpBuildError::Io { path, source } => {
                    problem = Self::io(
                        code,
                        format!("Ripht couldn't read '{}'.", path.display()),
                        source,
                    );
                }
                PhpBuildError::Lease(source) => {
                    problem = Self::store(source).with_code(code);
                }
                PhpBuildError::UnsupportedLinkPlanSchema { .. } => {
                    problem = Self::other_ripht_build(bundle, &[])?;
                }
                _ => {}
            }
        }
        Some(problem)
    }

    /// Builds a user-facing error when a PHP build's link-plan schema comes
    /// from another Ripht version, or returns `None` for any other error.
    ///
    /// For builds staged by an older Ripht, suggests the `ripht use <branch>`
    /// command (plus `extra` flags such as `--global`) to replace it.
    pub(crate) fn other_ripht_build(error: &PhpBuildError, extra: &[&str]) -> Option<Self> {
        let PhpBuildError::UnsupportedLinkPlanSchema { php_version, .. } = error else {
            return None;
        };
        let code = error.code();
        if code == "build_from_newer_ripht" {
            let problem = Self::reported(
                code,
                format!("PHP {php_version} was made by a newer Ripht. Update Ripht to use it."),
            )
            .debug(error);
            return Some(if cfg!(windows) {
                problem
            } else {
                problem.next(["ripht", "builds"])
            });
        }
        let branch = PhpRelease::parse(php_version)
            .map_or_else(|| php_version.clone(), |release| release.branch());
        Some(
            Self::reported(
                code,
                format!("PHP {php_version} was made by an older Ripht."),
            )
            .debug(error)
            .next_build(
                ["ripht", "use", branch.as_str()]
                    .into_iter()
                    .chain(extra.iter().copied()),
            ),
        )
    }

    pub(crate) fn debug(mut self, error: impl fmt::Display) -> Self {
        self.debug_detail = Some(error.to_string());
        self
    }

    /// Names the PHP build command to run next. Windows refuses those commands
    /// and installs builds from the release.
    pub(crate) fn next_build(
        mut self,
        arguments: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        if cfg!(windows) {
            self.why = Some("Run `ripht setup --from <release-dir>` with the folder this Ripht was installed from.".to_owned());
            return self;
        }
        self.next(arguments)
    }

    pub(crate) fn next(mut self, arguments: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.next = Some(NextCommand(arguments.into_iter().map(Into::into).collect()));
        self
    }

    pub(crate) fn external(mut self, source: Source, detail: impl fmt::Display) -> Self {
        self.source = source;
        self.detail = Some(detail.to_string());
        self
    }

    pub(crate) fn with_code(mut self, code: &'static str) -> Self {
        self.code = code;
        self
    }

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn store<E: Error + 'static>(error: &BuildStoreError<E>) -> Self {
        let code = error.code();
        let problem = Self::reported(
            code,
            catalog_message(code).expect("registered PHP build error"),
        );
        let problem = match error {
            BuildStoreError::BuildNotFound { name } => {
                Self::reported(code, format!("PHP build '{name}' is not installed."))
                    .next_build(["ripht", "builds"])
            }
            BuildStoreError::NoCurrentBuild
            | BuildStoreError::CurrentUnusable { .. }
            | BuildStoreError::BuildMissing { .. } => problem.next_build(["ripht", "builds"]),
            BuildStoreError::BuildChanged { name } => {
                problem.next_build(["ripht", "use", name.as_str()])
            }
            BuildStoreError::BuildIsDefault { .. } => {
                problem.next_build(["ripht", "use", "--global"])
            }
            BuildStoreError::Storage(BuildPublicationStoreError::PublisherBusy { .. }) => {
                Self::reported(
                    code,
                    "Another Ripht command is changing your PHP builds. Try again when it ends.",
                )
            }
            BuildStoreError::Storage(BuildPublicationStoreError::TransactionRetained {
                path,
                reason,
            }) => Self::reported(
                code,
                "Ripht can't finish an interrupted change to your PHP builds.",
            )
            .external(Source::Ripht, reason)
            .next(["rm", "-r", &path.to_string_lossy()]),
            BuildStoreError::Storage(BuildPublicationStoreError::Io { source, .. }) => {
                problem.external(Source::Os, source)
            }
            BuildStoreError::Validation { source, .. } => {
                Self::from_library(source).map_or(problem, |failure| failure.with_code(code))
            }
            _ => problem,
        };
        problem.debug(error)
    }

    pub(crate) fn io(
        code: &'static str,
        message: impl Into<Cow<'static, str>>,
        error: &io::Error,
    ) -> Self {
        Self::reported(code, message).external(Source::Os, error)
    }

    pub(crate) fn unexplained(error: &dyn Error, strict: bool) -> Self {
        assert!(!strict, "unreported CLI error: {error}");
        let mut problem =
            Self::reported("internal_unexplained", "Ripht couldn't finish the command.");
        problem.debug_detail = Some(error.to_string());
        problem
    }

    pub(crate) fn log_message(&self) -> String {
        let mut report = self.message().into_owned();
        if let Some(detail) = self.detail(enabled("RIPHT_DEBUG")) {
            if self.source == Source::Ripht {
                report.push_str(&format!(" {detail}"));
            } else {
                report.push_str(&format!(" [{}] {detail}", self.source.tag()));
            }
        }
        if let Some(next) = &self.next {
            let command = next.shell_text();
            report.push_str(&format!(" Next, run {command}."));
        }
        report.replace(['\r', '\n'], " ")
    }

    pub(crate) fn print_stderr(&self) {
        let _ = self.write_to(io::stderr().lock(), enabled("RIPHT_DEBUG"));
    }

    pub(crate) fn json(&self) -> JsonProblem<'_> {
        JsonProblem {
            code: self.code,
            source: self.source,
            message: self.message(),
            phase: None,
            next: self.next.as_ref(),
            detail: self.detail(enabled("RIPHT_DEBUG")),
        }
    }

    fn message(&self) -> Cow<'_, str> {
        match &self.why {
            Some(why) => Cow::Owned(format!("{} {why}", self.what)),
            None => Cow::Borrowed(&self.what),
        }
    }

    fn detail(&self, debug: bool) -> Option<&str> {
        let debug_detail = if debug {
            self.debug_detail.as_deref()
        } else {
            None
        };
        self.detail.as_deref().or(debug_detail)
    }

    fn write_to(&self, mut output: impl Write, debug: bool) -> io::Result<()> {
        writeln!(output, "error: {}", self.message())?;
        if let Some(detail) = self.detail(debug) {
            if self.source == Source::Ripht {
                writeln!(output, "  {detail}")?;
            } else {
                writeln!(output, "  [{}] {detail}", self.source.tag())?;
            }
        }
        if let Some(next) = &self.next {
            let command = next.shell_text();
            writeln!(output, "  next: {command}")?;
        }
        Ok(())
    }
}

fn shell_argument(value: &str) -> Cow<'_, str> {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./=:".contains(&byte))
    {
        return Cow::Borrowed(value);
    }
    Cow::Owned(format!("'{}'", value.replace('\'', "'\\''")))
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl Error for Problem {}

fn config_problem(error: &ConfigError, mut problem: Problem) -> Problem {
    use ConfigError::{
        InvalidSection, InvalidValue, MalformedFile, PhpIniNotString, ReadFile, UnknownKey,
    };
    match error {
        ReadFile { file, reason } => {
            problem.what = format!("Ripht couldn't read '{}'.", file.display()).into();
            problem.source = Source::Os;
            problem.detail = Some(reason.to_string());
        }
        PhpIniNotString {
            file,
            location,
            quoted,
            ..
        } => {
            problem.what = format!("Write the [php.ini] value as a string: {quoted}").into();
            problem.why = Some(location.map_or_else(
                || format!("Check '{}'.", file.display()),
                |position| format!("Check '{}' at line {}.", file.display(), position.line),
            ));
        }
        MalformedFile { file, location }
        | UnknownKey { file, location }
        | InvalidSection { file, location } => {
            problem.why = Some(location.map_or_else(
                || format!("Check '{}'.", file.display()),
                |position| {
                    format!(
                        "Check '{}' at line {}, column {}.",
                        file.display(),
                        position.line,
                        position.column
                    )
                },
            ));
        }
        InvalidValue { key, site } => {
            let setting = match key {
                ConfigKey::PublicRoot => "the public directory",
                ConfigKey::FrontController => "the PHP entry script",
                ConfigKey::PhpBuild => "the PHP build name",
                ConfigKey::BuildStore => "the directory for PHP builds",
                ConfigKey::Address => "the listening address",
                ConfigKey::Workers => "the number of PHP workers",
                ConfigKey::TraceInclude | ConfigKey::TraceExclude => "the trace patterns",
                ConfigKey::WriteTimeout => "the write timeout, a whole number of ms, s, m or h",
                _ => "the setting",
            };
            problem.what = format!("Check {setting}.").into();
            if let Some(file) = &site.file {
                problem.why = Some(format!("See '{}'.", file.display()));
            }
        }
        _ => {}
    }
    problem
}

impl From<ConfigError> for Box<Problem> {
    fn from(error: ConfigError) -> Self {
        Box::new(Problem::from_library(&error).expect("registered project settings error"))
    }
}

pub(crate) fn enabled(variable: &str) -> bool {
    std::env::var_os(variable).as_deref() == Some(OsStr::new("1"))
}

pub(crate) fn json_requested(arguments: &[OsString]) -> bool {
    arguments
        .iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json")
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use ripht_runtime_manifest::BuildName;

    use super::*;

    #[test]
    fn library_codes_have_a_plain_message() {
        for codes in LIBRARY_CODES {
            for code in *codes {
                let message =
                    catalog_message(code).unwrap_or_else(|| panic!("missing message for {code}"));
                assert_plain(message);
            }
        }
        for code in BuildPublicationStoreError::ALL_CODES {
            assert_plain(catalog_message(code).expect("publication error message"));
        }

        let error = ConfigError::DuplicateEnvironment {
            key: ripht::config::ConfigKey::Workers,
        };
        let classified = Problem::from_library(&error).unwrap();
        assert_eq!(classified.code, error.code());
        assert_eq!(
            classified.message(),
            "An environment setting was supplied twice."
        );
    }

    fn assert_plain(message: &str) {
        const INTERNAL_TERMS: &[&str] = &[
            "generation",
            "store",
            "bundle",
            "provider",
            "recipe",
            "digest",
            "prefix",
            "selector",
            "artifact",
        ];
        for word in message.split(|character: char| !character.is_ascii_alphabetic()) {
            assert!(!INTERNAL_TERMS.contains(&word), "{message}");
        }
    }

    #[test]
    fn the_usage_catalog_uses_plain_messages_and_valid_commands() {
        for arguments in [
            &["ripht", "not-a-command"][..],
            &["ripht", "serve", "--bogus"][..],
            &["ripht", "serve", "--workers", "0"][..],
        ] {
            let error = Cli::try_parse_from(arguments).unwrap_err();
            let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
            let problem = Problem::usage(&error, &arguments);
            assert_plain(&problem.what);

            let next = problem.next.as_ref().unwrap();
            match Cli::try_parse_from(&next.0) {
                Ok(_) => {}
                Err(error) => assert_eq!(error.kind(), ErrorKind::DisplayHelp),
            }
            let mut text = Vec::new();
            problem.write_to(&mut text, false).unwrap();
            assert!(!String::from_utf8(text).unwrap().contains("Usage:"));
        }
    }

    #[test]
    fn a_missing_build_names_a_command_this_platform_runs() {
        let error = BuildStoreError::<PhpBuildError>::BuildNotFound {
            name: BuildName::parse("8.5").unwrap(),
        };

        let problem = Problem::store(&error);

        if cfg!(windows) {
            assert_eq!(
                problem.message(),
                "PHP build '8.5' is not installed. Run `ripht setup --from <release-dir>` with the folder this Ripht was installed from."
            );
            assert!(problem.next.is_none());
        } else {
            assert_eq!(problem.message(), "PHP build '8.5' is not installed.");
            assert_eq!(problem.next.unwrap().0, ["ripht", "builds"]);
        }
    }

    #[test]
    fn an_unfinished_change_names_its_folder_and_the_command_that_removes_it() {
        let error = BuildStoreError::<PhpBuildError>::Storage(
            BuildPublicationStoreError::TransactionRetained {
                path: "/store/transactions/.txn-1-1".into(),
                reason: "unsupported publication intent schema".to_owned(),
            },
        );
        let mut output = Vec::new();

        Problem::store(&error).write_to(&mut output, false).unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "error: Ripht can't finish an interrupted change to your PHP builds.\n  \
             unsupported publication intent schema\n  \
             next: rm -r /store/transactions/.txn-1-1\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_library_without_a_license_is_named() {
        let error =
            BuildTreeError::Licenses(ripht_build::static_php_cli::LicenseError::MissingArtifact {
                artifact: "libuv".to_owned(),
            });
        let problem = Problem::from_library(&error).unwrap();

        assert_eq!(problem.code(), "license_invalid");
        assert!(problem.log_message().contains("\"libuv\""), "{problem:?}");
    }

    #[test]
    fn a_running_install_is_named_as_another_command() {
        let error =
            BuildStoreError::<PhpBuildError>::Storage(BuildPublicationStoreError::PublisherBusy {
                root: "builds".into(),
            });

        let problem = Problem::store(&error);

        assert_eq!(problem.code, "store_busy");
        assert_eq!(
            problem.message(),
            "Another Ripht command is changing your PHP builds. Try again when it ends."
        );
    }

    #[test]
    fn the_composer_next_command_quotes_application_paths() {
        let command = NextCommand(
            ["ripht", "ext", "check", "--app", "Cedar Cable"]
                .map(String::from)
                .into(),
        );
        assert!(Cli::try_parse_from(&command.0).is_ok());
        assert_eq!(command.shell_text(), "ripht ext check --app 'Cedar Cable'");
    }

    #[test]
    fn external_diagnostics_keep_the_text_after_their_source_tag() {
        for source in [
            Source::Os,
            Source::Php,
            Source::Spc,
            Source::Composer,
            Source::Cargo,
        ] {
            let mut problem = Problem::reported("external_failed", "The command stopped.");
            problem.source = source;
            problem.detail = Some("first line\nsecond  line".into());
            let mut output = Vec::new();
            problem.write_to(&mut output, false).unwrap();

            assert_eq!(
                String::from_utf8(output).unwrap(),
                format!(
                    "error: The command stopped.\n  [{}] first line\nsecond  line\n",
                    source.tag()
                )
            );
        }
    }

    #[test]
    fn unexplained_errors_have_a_plain_default_and_a_strict_failure() {
        let detail = io::Error::other("private technical detail");
        let problem = Problem::unexplained(&detail, false);
        assert_eq!(problem.code, "internal_unexplained");
        let mut output = Vec::new();
        problem.write_to(&mut output, false).unwrap();
        assert_eq!(output, b"error: Ripht couldn't finish the command.\n");

        output.clear();
        problem.write_to(&mut output, true).unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("private technical detail")
        );
        assert!(
            std::panic::catch_unwind(|| Problem::unexplained(
                &io::Error::other("unreported"),
                true
            ))
            .is_err()
        );
    }
}
