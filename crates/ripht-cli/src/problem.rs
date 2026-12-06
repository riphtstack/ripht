use std::borrow::Cow;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};

use clap::CommandFactory;
use clap::error::{ContextKind, ErrorKind};
use serde::Serialize;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use ripht::advanced::build::{
    RuntimeAssemblyError, RuntimeBuildError, RuntimePublicationStoreError, RuntimeStoreError,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use ripht::advanced::runtime::RuntimeBundleError;
use ripht::config::ConfigError;

use crate::Cli;

const LIBRARY_CATALOG: &[(&[&str], &str)] = &[
    (
        ConfigError::ALL_CODES,
        "Ripht couldn't use the application configuration.",
    ),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    (
        RuntimeBundleError::ALL_CODES,
        "Ripht couldn't load this PHP build.",
    ),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    (
        RuntimeStoreError::<RuntimeBundleError>::ALL_CODES,
        "Ripht couldn't use this PHP build.",
    ),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    (
        RuntimeAssemblyError::ALL_CODES,
        "Ripht couldn't finish building PHP.",
    ),
];

fn catalog_message(code: &str) -> Option<&'static str> {
    LIBRARY_CATALOG
        .iter()
        .find_map(|(codes, message)| codes.contains(&code).then_some(*message))
}

fn library_code(error: &(dyn Error + 'static)) -> Option<&'static str> {
    if let Some(error) = error.downcast_ref::<ConfigError>() {
        return Some(error.code());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if let Some(error) = error.downcast_ref::<RuntimeBundleError>() {
            return Some(error.code());
        }
        if let Some(error) = error.downcast_ref::<RuntimeStoreError<RuntimeBundleError>>() {
            return Some(error.code());
        }
        if let Some(error) = error.downcast_ref::<RuntimeAssemblyError>() {
            return Some(error.code());
        }
        if let Some(error) = error.downcast_ref::<RuntimeBuildError<RuntimeBundleError>>() {
            return Some(error.code());
        }
        if let Some(error) = error.downcast_ref::<RuntimePublicationStoreError>() {
            return Some(error.code());
        }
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
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(transparent)]
struct NextCommand(Vec<String>);

impl NextCommand {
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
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
        let mut problem = Self::reported(code, catalog_message(code)?);
        problem.debug_detail = Some(error.to_string());
        Some(problem)
    }

    pub(crate) fn unexplained(error: &dyn Error, strict: bool) -> Self {
        assert!(!strict, "unreported CLI error: {error}");
        let mut problem =
            Self::reported("internal_unexplained", "Ripht couldn't finish the command.");
        problem.debug_detail = Some(error.to_string());
        problem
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
            writeln!(output, "  next: {}", next.0.join(" "))?;
        }
        Ok(())
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl Error for Problem {}

impl From<ConfigError> for Box<Problem> {
    fn from(error: ConfigError) -> Self {
        let mut problem = Problem::reported(
            error.code(),
            "Ripht couldn't use the application configuration.",
        );
        problem.debug_detail = Some(error.to_string());
        Box::new(problem)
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

    use super::*;

    #[test]
    fn library_codes_have_a_plain_message() {
        for (codes, _) in LIBRARY_CATALOG {
            for code in *codes {
                let message =
                    catalog_message(code).unwrap_or_else(|| panic!("missing message for {code}"));
                assert_plain(message);
            }
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        for code in RuntimePublicationStoreError::ALL_CODES {
            assert_plain(catalog_message(code).expect("publication error message"));
        }

        let error = ConfigError::ConflictingScripts;
        let classified = Problem::from_library(&error).unwrap();
        assert_eq!(classified.code, error.code());
        assert_eq!(
            classified.message(),
            "Ripht couldn't use the application configuration."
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
