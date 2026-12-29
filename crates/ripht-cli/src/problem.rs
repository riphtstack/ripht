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
use std::path::Path;

use clap::CommandFactory;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use serde::Serialize;

use ripht::PhpBuildError;
#[cfg(unix)]
use ripht::advanced::build::BuildTreeError;
use ripht::advanced::build::{
    BuildPublicationStoreError, BuildStoreError, LINK_PLAN_SCHEMA_VERSION,
};
use ripht::advanced::execution::php_path;
use ripht::config::{ConfigError, ConfigKey, ConfigSource, ValueError};
use ripht_runtime_manifest::{NAMES_FILE, SELECTION_FILE};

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
        "config_directory_unavailable" => "Ripht could not open the working directory.",
        "config_file_unreadable" => "Ripht could not read the project settings.",
        "config_toml_invalid" => "The project settings contain invalid TOML.",
        "config_key_unknown" => "The project settings contain an unknown setting.",
        "config_section_invalid" => "A section of the project settings has the wrong format.",
        "config_value_invalid" => "A project setting has an invalid value.",
        "config_environment_duplicate" => "An environment setting was supplied twice.",
        "config_front_controller_outside_public" => {
            "The front-controller script (relative to the application root, such as public/index.php) must be inside the public directory."
        }
        "config_trusted_proxies_incomplete" => {
            "Trusted proxies need both their networks and their headers."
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
        "build_artifact_invalid" => "The PHP build contains a file Ripht cannot use.",
        "build_lease_failed" => "Ripht could not keep the PHP build open.",
        "build_changed" => "The PHP build changed while Ripht was opening it.",
        "build_target_mismatch" => {
            "This PHP build is for a different operating system or processor."
        }
        "build_host_unsupported" | "store_unsupported" => "Ripht cannot use this PHP build here.",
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
        "build_invalid" => "Ripht could not validate the PHP build.",
        "build_not_ready" => "This PHP build is still being prepared or is incomplete.",
        "selector_ambiguous" => "More than one PHP build matches that value.",
        "selector_invalid" => "Enter a PHP version or a valid build name.",
        "store_busy" => {
            "Another Ripht command is changing your PHP builds. Try again when it finishes."
        }
        "store_failed" => "Ripht could not read or save your PHP builds.",
        "recipe_invalid" => "The PHP build settings are invalid.",
        "build_failed" => "Ripht could not finish building PHP.",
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
    #[cfg_attr(
        all(windows, not(test)),
        expect(dead_code, reason = "Windows runs no php of a stored build")
    )]
    Php,
    #[cfg_attr(
        all(windows, not(test)),
        expect(dead_code, reason = "Windows runs no static-php-cli")
    )]
    Spc,
    Composer,
    Cargo,
    #[cfg_attr(windows, expect(dead_code, reason = "Windows runs no Git"))]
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

/// Closed set of CLI command labels emitted in `ripht.cli` JSON responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[allow(dead_code, reason = "complete closed set of ripht.cli command labels")]
pub(crate) enum CommandName {
    #[serde(rename = "cli")]
    Cli,
    #[serde(rename = "run")]
    Run,
    #[serde(rename = "serve")]
    Serve,
    #[serde(rename = "use")]
    Use,
    #[serde(rename = "builds")]
    Builds,
    #[serde(rename = "add")]
    Add,
    #[serde(rename = "remove")]
    Remove,
    #[serde(rename = "clean")]
    Clean,
    #[serde(rename = "setup")]
    Setup,
    #[serde(rename = "spc")]
    Spc,
    #[serde(rename = "build")]
    Build,
    #[serde(rename = "app")]
    App,
    #[serde(rename = "ext.list")]
    ExtList,
    #[serde(rename = "ext.check")]
    ExtCheck,
    #[serde(rename = "doctor")]
    Doctor,
}

impl CommandName {
    #[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
    pub(crate) const fn display_name(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Run => "run",
            Self::Serve => "serve",
            Self::Use => "use",
            Self::Builds => "builds",
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Clean => "clean",
            Self::Setup => "setup",
            Self::Spc => "spc",
            Self::Build => "build",
            Self::App => "app",
            Self::ExtList => "ext list",
            Self::ExtCheck => "ext check",
            Self::Doctor => "doctor",
        }
    }
}

/// Closed set of failure phases emitted in `ripht.cli` JSON error objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "building PHP requires macOS or Linux")
)]
pub(crate) enum ProblemPhase {
    Application,
    Build,
    Cargo,
    Config,
    Download,
    Inputs,
    Link,
    Probe,
    ProbePath,
    Resolver,
    Tools,
    Worker,
}

/// Closed set of error codes originating in `ripht-cli`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "some codes are only constructed on Unix or Windows"
)]
pub(crate) enum CliProblemCode {
    AppFailed,
    ApplicationPathInvalid,
    ApplicationUnavailable,
    BuildFromNewerRipht,
    BuildFromOlderRipht,
    BuildInUse,
    BuildInvalid,
    BuildLoadFailed,
    BuildNotFound,
    BuildStoreUnavailable,
    BundledPhpFailed,
    BundledPhpMismatch,
    CargoCheckInconclusive,
    CargoCheckUnavailable,
    CargoMissing,
    CargoPhpUnavailable,
    CargoRustflagsConflict,
    CargoVersionUnavailable,
    CargoVersionUnsupported,
    ChildAutoloadMissing,
    CompilerMissing,
    CompilerUnavailable,
    ComposerUnsatisfied,
    ConfigDirectoryUnavailable,
    ConfigInvalid,
    ConfigWriteFailed,
    CraftInvalid,
    CraftUnreadable,
    DoctorFailed,
    DownloadPhpMismatch,
    DownloadsUnavailable,
    GitMissing,
    GlobalBuildStoreConflict,
    InternalUnexplained,
    LinkExists,
    LinkFailed,
    LoggingInvalid,
    PhpBuildCanceled,
    PhpBuildFailed,
    PhpBuildInvalid,
    PhpBuildSpace,
    PhpDownloadFailed,
    PhpDownloadUnavailable,
    PhpExecFailed,
    PhpExecutableMissing,
    PhpHomeUnavailable,
    PhpInstallFailed,
    PhpLeaseFailed,
    PhpLinkFailed,
    PhpProbeFailed,
    PhpStartupFailed,
    PhpVersionMismatch,
    ProbePathInvalid,
    SelectorInvalid,
    ServeApplicationInvalid,
    ServeBuildMismatch,
    ServeExtensionsInvalid,
    ServeFailed,
    ServePhpIniTooLong,
    ServeResolverInvalid,
    ServeRequestsAbandoned,
    ServeStartFailed,
    ServeStopFailed,
    ServeWorkerFailed,
    ServeWorkerNotReady,
    ServeWorkerStartupTimeout,
    ServeWorkerUnavailable,
    ServeWorkersInvalid,
    SetupBinUnsupported,
    SetupReleaseMismatch,
    SetupReleaseMissing,
    SourceArchiveInvalid,
    SourceDownloadFailed,
    SpcConfigInvalid,
    SpcNotFound,
    SpcSourceInvalid,
    SpcStartFailed,
    SpcVersionUnavailable,
    SpcVersionUnsupported,
    UnsupportedPlatform,
    UsageInvalid,
    VerificationFailed,
    WorkerBuildFailed,
}

impl CliProblemCode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::AppFailed => "app_failed",
            Self::ApplicationPathInvalid => "application_path_invalid",
            Self::ApplicationUnavailable => "application_unavailable",
            Self::BuildFromNewerRipht => "build_from_newer_ripht",
            Self::BuildFromOlderRipht => "build_from_older_ripht",
            Self::BuildInUse => "build_in_use",
            Self::BuildInvalid => "build_invalid",
            Self::BuildLoadFailed => "build_load_failed",
            Self::BuildNotFound => "build_not_found",
            Self::BuildStoreUnavailable => "build_store_unavailable",
            Self::BundledPhpFailed => "bundled_php_failed",
            Self::BundledPhpMismatch => "bundled_php_mismatch",
            Self::CargoCheckInconclusive => "cargo_check_inconclusive",
            Self::CargoCheckUnavailable => "cargo_check_unavailable",
            Self::CargoMissing => "cargo_missing",
            Self::CargoPhpUnavailable => "cargo_php_unavailable",
            Self::CargoRustflagsConflict => "cargo_rustflags_conflict",
            Self::CargoVersionUnavailable => "cargo_version_unavailable",
            Self::CargoVersionUnsupported => "cargo_version_unsupported",
            Self::ChildAutoloadMissing => "child_autoload_missing",
            Self::CompilerMissing => "compiler_missing",
            Self::CompilerUnavailable => "compiler_unavailable",
            Self::ComposerUnsatisfied => "composer_unsatisfied",
            Self::ConfigDirectoryUnavailable => "config_directory_unavailable",
            Self::ConfigInvalid => "config_invalid",
            Self::ConfigWriteFailed => "config_write_failed",
            Self::CraftInvalid => "craft_invalid",
            Self::CraftUnreadable => "craft_unreadable",
            Self::DoctorFailed => "doctor_failed",
            Self::DownloadPhpMismatch => "download_php_mismatch",
            Self::DownloadsUnavailable => "downloads_unavailable",
            Self::GitMissing => "git_missing",
            Self::GlobalBuildStoreConflict => "global_build_store_conflict",
            Self::InternalUnexplained => "internal_unexplained",
            Self::LinkExists => "link_exists",
            Self::LinkFailed => "link_failed",
            Self::LoggingInvalid => "logging_invalid",
            Self::PhpBuildCanceled => "php_build_canceled",
            Self::PhpBuildFailed => "php_build_failed",
            Self::PhpBuildInvalid => "php_build_invalid",
            Self::PhpBuildSpace => "php_build_space",
            Self::PhpDownloadFailed => "php_download_failed",
            Self::PhpDownloadUnavailable => "php_download_unavailable",
            Self::PhpExecFailed => "php_exec_failed",
            Self::PhpExecutableMissing => "php_executable_missing",
            Self::PhpHomeUnavailable => "php_home_unavailable",
            Self::PhpInstallFailed => "php_install_failed",
            Self::PhpLeaseFailed => "php_lease_failed",
            Self::PhpLinkFailed => "php_link_failed",
            Self::PhpProbeFailed => "php_probe_failed",
            Self::PhpStartupFailed => "php_startup_failed",
            Self::PhpVersionMismatch => "php_version_mismatch",
            Self::ProbePathInvalid => "probe_path_invalid",
            Self::SelectorInvalid => "selector_invalid",
            Self::ServeApplicationInvalid => "serve_application_invalid",
            Self::ServeBuildMismatch => "serve_build_mismatch",
            Self::ServeExtensionsInvalid => "serve_extensions_invalid",
            Self::ServeFailed => "serve_failed",
            Self::ServePhpIniTooLong => "serve_php_ini_too_long",
            Self::ServeResolverInvalid => "serve_resolver_invalid",
            Self::ServeRequestsAbandoned => "serve_requests_abandoned",
            Self::ServeStartFailed => "serve_start_failed",
            Self::ServeStopFailed => "serve_stop_failed",
            Self::ServeWorkerFailed => "serve_worker_failed",
            Self::ServeWorkerNotReady => "serve_worker_not_ready",
            Self::ServeWorkerStartupTimeout => "serve_worker_startup_timeout",
            Self::ServeWorkerUnavailable => "serve_worker_unavailable",
            Self::ServeWorkersInvalid => "serve_workers_invalid",
            Self::SetupBinUnsupported => "setup_bin_unsupported",
            Self::SetupReleaseMismatch => "setup_release_mismatch",
            Self::SetupReleaseMissing => "setup_release_missing",
            Self::SourceArchiveInvalid => "source_archive_invalid",
            Self::SourceDownloadFailed => "source_download_failed",
            Self::SpcConfigInvalid => "spc_config_invalid",
            Self::SpcNotFound => "spc_not_found",
            Self::SpcSourceInvalid => "spc_source_invalid",
            Self::SpcStartFailed => "spc_start_failed",
            Self::SpcVersionUnavailable => "spc_version_unavailable",
            Self::SpcVersionUnsupported => "spc_version_unsupported",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::UsageInvalid => "usage_invalid",
            Self::VerificationFailed => "verification_failed",
            Self::WorkerBuildFailed => "worker_build_failed",
        }
    }
}

/// Error code carried by a CLI problem: either CLI-originated or forwarded from
/// a Ripht library crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProblemCode {
    Cli(CliProblemCode),
    Library(&'static str),
}

impl ProblemCode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Cli(code) => code.as_str(),
            Self::Library(code) => code,
        }
    }
}

impl From<CliProblemCode> for ProblemCode {
    fn from(code: CliProblemCode) -> Self {
        Self::Cli(code)
    }
}

#[derive(Serialize)]
pub(crate) struct JsonProblem<'a> {
    pub(crate) code: &'static str,
    source: Source,
    pub(crate) message: Cow<'a, str>,
    phase: Option<ProblemPhase>,
    next: Option<&'a NextCommand>,
    detail: Option<&'a str>,
}

impl JsonProblem<'_> {
    pub(crate) fn phase(mut self, phase: Option<ProblemPhase>) -> Self {
        self.phase = phase;
        self
    }
}

impl JsonProblem<'static> {
    pub(crate) fn reported(
        code: impl Into<ProblemCode>,
        message: impl Into<Cow<'static, str>>,
        phase: Option<ProblemPhase>,
    ) -> Self {
        Self {
            code: code.into().as_str(),
            source: Source::Ripht,
            message: message.into(),
            phase,
            next: None,
            detail: None,
        }
    }
}

const SHOW_CAUSE: &str = "Set RIPHT_DEBUG=1 and run the command again to see the cause.";

impl Problem {
    pub(crate) fn reported(
        code: impl Into<ProblemCode>,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            code: code.into().as_str(),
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
            .map(|arg| format!("'{}'", printable(&arg)))
            .unwrap_or_default();

        if let Some(invalid) = context_text(ContextKind::InvalidValue) {
            why = format!("'{}' for {why}", printable(&invalid));
            if let Some(valid) =
                context_text(ContextKind::ValidValue).filter(|values| !values.is_empty())
            {
                why.push_str(&format!(" (expected one of: {})", printable(&valid)));
            } else if let Some(reason) = error.source() {
                why.push_str(&format!(" ({})", printable(&reason.to_string())));
            }
        }
        if let Some(suggestion) = context_text(ContextKind::SuggestedSubcommand)
            .or_else(|| context_text(ContextKind::SuggestedArg))
            .filter(|suggestion| !suggestion.is_empty())
        {
            why.push_str(&format!(". Did you mean '{}'?", printable(&suggestion)));
        }

        let mut problem = Self::reported(CliProblemCode::UsageInvalid, what);
        problem.why = (!why.is_empty()).then_some(why);
        if let Some(what) = too_large(error).or_else(|| conflict(error)) {
            problem.what = what.into();
            problem.why = None;
        }
        problem.next = Some(NextCommand::help(arguments));
        problem.debug_detail = Some(error.render().to_string());
        problem
    }

    pub(crate) fn with_debug(
        code: impl Into<ProblemCode>,
        message: &'static str,
        error: &dyn Error,
    ) -> Box<Self> {
        let mut problem = Self::reported(code, message);
        problem.debug_detail = Some(error.to_string());
        Box::new(problem)
    }

    pub(crate) fn startup(error: &(dyn Error + 'static)) -> Self {
        let mut problem = Self::reported(
            CliProblemCode::PhpStartupFailed,
            "Ripht could not start PHP.",
        );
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
        let mut problem =
            Self::reported(ProblemCode::Library(code), catalog_message(code)?).debug(error);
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
                        ProblemCode::Library(code),
                        format!("Ripht could not read '{}'.", php_path(path).display()),
                        source,
                    );
                }
                PhpBuildError::Lease(source) => {
                    problem = Self::store(source).with_code(ProblemCode::Library(code));
                }
                PhpBuildError::UnsupportedLinkPlanSchema {
                    php_version, found, ..
                } => {
                    problem = if *found < LINK_PLAN_SCHEMA_VERSION {
                        Self::older_build(php_version)
                    } else {
                        Self::newer_build(php_version)
                    }
                    .debug(error);
                }
                _ => {}
            }
        }
        Some(problem)
    }

    pub(crate) fn older_build(php_version: &str) -> Self {
        Self::reported(
            CliProblemCode::BuildFromOlderRipht,
            format!("PHP {php_version} was made by an older Ripht."),
        )
    }

    pub(crate) fn newer_build(php_version: &str) -> Self {
        Self::reported(
            CliProblemCode::BuildFromNewerRipht,
            format!("PHP {php_version} was made by a newer Ripht. Update Ripht to use it."),
        )
    }

    /// Reports that `store` holds no build `name`, which `origin` asked for.
    pub(crate) fn not_installed(name: &str, origin: &str, store: &Path) -> Self {
        Self::reported(
            CliProblemCode::BuildNotFound,
            format!(
                "PHP build '{name}'{origin} is not installed in '{}'.",
                php_path(store).display()
            ),
        )
    }

    /// Reports that the PHP build `name` is damaged, with this problem as the cause.
    pub(crate) fn of_damaged_build(mut self, name: &str) -> Self {
        self.what = format!("PHP build '{name}' is damaged. {}", self.message()).into();
        self.why = None;
        self
    }

    /// Replaces the message, and keeps the code and the cause.
    pub(crate) fn saying(mut self, message: impl Into<Cow<'static, str>>) -> Self {
        self.what = message.into();
        self
    }

    /// Says what to do where no command helps.
    pub(crate) fn advice(mut self, advice: impl Into<String>) -> Self {
        self.why = Some(advice.into());
        self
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
            self.why = Some("Run `ripht setup --from <release-dir>` with the directory this Ripht was installed from.".to_owned());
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

    pub(crate) fn with_code(mut self, code: impl Into<ProblemCode>) -> Self {
        self.code = code.into().as_str();
        self
    }

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn store<E: Error + 'static>(error: &BuildStoreError<E>) -> Self {
        let code = error.code();
        let problem = Self::reported(
            ProblemCode::Library(code),
            catalog_message(code).expect("registered PHP build error"),
        );
        let problem = match error {
            BuildStoreError::BuildNotFound { name } => Self::reported(
                ProblemCode::Library(code),
                format!("PHP build '{name}' is not installed."),
            ),
            BuildStoreError::LeaseContended => {
                return Self::reported(
                    CliProblemCode::BuildInUse,
                    "This PHP build is in use. Try again when the programs that use it have ended.",
                );
            }
            BuildStoreError::BuildChanged { name } => {
                problem.next_build(["ripht", "use", name.as_str()])
            }
            BuildStoreError::Storage(BuildPublicationStoreError::PublisherBusy { .. }) => {
                return problem;
            }
            BuildStoreError::Storage(BuildPublicationStoreError::TransactionRetained {
                path,
                reason,
            }) => Self::reported(
                ProblemCode::Library(code),
                "Ripht cannot finish an interrupted change to your PHP builds.",
            )
            .external(Source::Ripht, reason)
            .next(["rm", "-r", &php_path(path).to_string_lossy()]),
            BuildStoreError::Storage(BuildPublicationStoreError::Io { path, source, .. })
                if source.kind() == io::ErrorKind::InvalidData
                    && (path.ends_with(NAMES_FILE) || path.ends_with(SELECTION_FILE)) =>
            {
                return Self::reported(ProblemCode::Library(code), damaged_record(path, source));
            }
            BuildStoreError::Storage(BuildPublicationStoreError::Io { path, source, .. }) => {
                Self::io(
                    ProblemCode::Library(code),
                    format!(
                        "Ripht could not read or change '{}'.",
                        php_path(path).display()
                    ),
                    source,
                )
            }
            BuildStoreError::Validation { source, .. } => Self::from_library(source)
                .map_or(problem, |failure| {
                    failure.with_code(ProblemCode::Library(code))
                }),
            _ => problem,
        };
        problem.debug(error)
    }

    pub(crate) fn io(
        code: impl Into<ProblemCode>,
        message: impl Into<Cow<'static, str>>,
        error: &io::Error,
    ) -> Self {
        Self::reported(code, message).external(Source::Os, error)
    }

    pub(crate) fn unexplained(error: &dyn Error, strict: bool) -> Self {
        assert!(!strict, "unreported CLI error: {error}");
        let mut problem = Self::reported(
            CliProblemCode::InternalUnexplained,
            "Ripht could not finish the command.",
        );
        problem.debug_detail = Some(error.to_string());
        problem
    }

    pub(crate) fn log_message(&self) -> String {
        let debug = is_env_enabled("RIPHT_DEBUG");
        let mut report = self.message().into_owned();
        if let Some(detail) = self.detail(debug) {
            if self.source == Source::Ripht {
                report.push_str(&format!(" {detail}"));
            } else {
                report.push_str(&format!(" [{}] {detail}", self.source.tag()));
            }
        }
        if let Some(next) = &self.next {
            let command = shell_text(&next.0);
            report.push_str(&format!(" Next, run {command}."));
        } else if !debug && self.leaves_out_its_cause() {
            report.push_str(&format!(" {SHOW_CAUSE}"));
        }
        report.replace(['\r', '\n'], " ")
    }

    pub(crate) fn print_stderr(&self) {
        let _ = self.write_to(io::stderr().lock(), is_env_enabled("RIPHT_DEBUG"));
    }

    pub(crate) fn json(&self) -> JsonProblem<'_> {
        JsonProblem {
            code: self.code,
            source: self.source,
            message: self.message(),
            phase: None,
            next: self.next.as_ref(),
            detail: self.detail(is_env_enabled("RIPHT_DEBUG")),
        }
    }

    fn message(&self) -> Cow<'_, str> {
        match &self.why {
            Some(why) => Cow::Owned(format!("{} {why}", self.what)),
            None => Cow::Borrowed(&self.what),
        }
    }

    /// Whether only `RIPHT_DEBUG=1` shows why this happened.
    fn leaves_out_its_cause(&self) -> bool {
        self.detail.is_none() && self.debug_detail.is_some()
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
            let command = shell_text(&next.0);
            writeln!(output, "  next: {command}")?;
        } else if !debug && self.leaves_out_its_cause() {
            writeln!(output, "  {SHOW_CAUSE}")?;
        }
        Ok(())
    }
}

/// `text` with an escape for every character that a terminal acts on instead of
/// showing it: control characters and marks that change the text's direction.
pub(crate) fn printable(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());

    for character in text.chars() {
        let turns_text = matches!(
            character,
            '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        );
        if turns_text || character.is_control() {
            shown.extend(character.escape_default());
        } else {
            shown.push(character);
        }
    }
    shown
}

/// Says that the record of PHP builds at `path` is damaged, and how to go on.
pub(crate) fn damaged_record(path: &Path, reason: &impl fmt::Display) -> String {
    let (record, way_out) = if path.ends_with(SELECTION_FILE) {
        (
            "The record of your default PHP build",
            "Delete the file and choose your default again with `ripht use <version> --global`.",
        )
    } else if cfg!(windows) {
        (
            "The list of your PHP builds",
            "Correct the file, or delete it and install your builds again with `ripht use`.",
        )
    } else {
        (
            "The list of your PHP builds",
            "Correct the file, or delete it and install your builds again with `ripht use` or `ripht add`.",
        )
    };

    format!(
        "{record} in '{}' is damaged: {}. {way_out}",
        php_path(path).display(),
        toml_reason(reason)
    )
}

/// A TOML parser's error in one line, without the text it quotes from the file.
pub(crate) fn toml_reason(error: &impl fmt::Display) -> String {
    let error = error.to_string();
    let mut lines = error.lines().filter(|line| !line.is_empty());
    let place = lines.next().unwrap_or_default();

    match lines.next_back() {
        Some(reason) => format!("{place}: {reason}"),
        None => place.to_owned(),
    }
}

/// `command` as a shell reads it.
pub(crate) fn shell_text(command: &[String]) -> String {
    command
        .iter()
        .map(|argument| shell_argument(argument))
        .collect::<Vec<_>>()
        .join(" ")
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

/// What is wrong with a flag's value that is over the flag's maximum.
fn too_large(error: &clap::Error) -> Option<String> {
    let maximum @ ValueError::TooLarge(_) = error.source()?.downcast_ref()? else {
        return None;
    };
    let argument = error.get(ContextKind::InvalidArg)?.to_string();
    let flag = argument.split(' ').next()?;
    let value = error.get(ContextKind::InvalidValue)?.to_string();

    Some(format!(
        "`{flag}` must be {maximum}, not '{}'.",
        printable(&value)
    ))
}

/// Which flag was given more than once, or cannot be used with which others.
fn conflict(error: &clap::Error) -> Option<String> {
    if error.kind() != ErrorKind::ArgumentConflict {
        return None;
    }
    let flag = |argument: &str| format!("`{}`", argument.split(' ').next().unwrap_or_default());
    let given = flag(&error.get(ContextKind::InvalidArg)?.to_string());
    let others = match error.get(ContextKind::PriorArg)? {
        ContextValue::String(other) => vec![flag(other)],
        ContextValue::Strings(others) => others.iter().map(|other| flag(other)).collect(),
        _ => return None,
    };

    Some(if others == [given.as_str()] {
        format!("{given} was given more than once.")
    } else {
        format!("{given} cannot be used with {}.", others.join(" or "))
    })
}

fn config_problem(error: &ConfigError, mut problem: Problem) -> Problem {
    if let ConfigError::ReadFile {
        file,
        reason: io::ErrorKind::NotFound,
    } = error
    {
        problem.what = format!(
            "The settings file '{}' does not exist.",
            php_path(file).display()
        )
        .into();
        problem.debug_detail = None;
        return problem;
    }
    if let ConfigError::TrustedProxiesIncomplete { set, site, .. } = error
        && site.source == ConfigSource::Cli
    {
        problem.what = if *set == ConfigKey::TrustedProxyNetworks {
            "`--trusted-proxy` needs `--trusted-proxy-header`: name the headers your proxy sets, such as `x-forwarded-for`."
        } else {
            "`--trusted-proxy-header` needs `--trusted-proxy`: name your proxy's address or network, such as 10.0.0.0/8."
        }
        .into();
        problem.debug_detail = None;
        return problem;
    }
    if let ConfigError::ReadFile { file, reason } = error {
        problem.what = format!("Ripht could not read '{}'.", php_path(file).display()).into();
        problem.source = Source::Os;
        problem.detail = Some(reason.to_string());
        return problem;
    }

    let mut what = format!("{error}.");
    if let Some(first) = what.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    problem.what = what.into();
    problem.debug_detail = None;
    problem
}

impl From<ConfigError> for Box<Problem> {
    fn from(error: ConfigError) -> Self {
        Box::new(Problem::from_library(&error).expect("registered project settings error"))
    }
}

pub(crate) fn is_env_enabled(variable: &str) -> bool {
    std::env::var_os(variable).as_deref() == Some(OsStr::new("1"))
}

pub(crate) fn is_json_requested(arguments: &[OsString]) -> bool {
    arguments
        .iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json")
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use ripht::config::{ConfigBuilder, ConfigOverrides};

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
            variable: "RIPHT_SERVE_WORKERS".into(),
        };
        let classified = Problem::from_library(&error).unwrap();
        assert_eq!(classified.code, error.code());
        assert_eq!(
            classified.message(),
            "The environment variable RIPHT_SERVE_WORKERS is set more than once."
        );
    }

    #[test]
    fn half_of_the_trusted_proxy_settings_names_the_other_half() {
        let app = tempfile::tempdir().unwrap();
        let refused = |overrides, toml: &str| {
            std::fs::write(app.path().join("ripht.toml"), toml).unwrap();
            let error = ConfigBuilder::new(app.path(), app.path().to_path_buf())
                .cli(overrides)
                .build()
                .unwrap_err();
            Problem::from_library(&error).unwrap().log_message()
        };

        let mut networks = ConfigOverrides::default();
        networks.trusted_proxy_networks = Some(vec!["10.0.0.0/8".to_owned()]);
        assert_eq!(
            refused(networks, ""),
            "`--trusted-proxy` needs `--trusted-proxy-header`: name the headers your proxy sets, such as `x-forwarded-for`."
        );

        let mut headers = ConfigOverrides::default();
        headers.trusted_proxy_headers = Some(vec!["x-forwarded-for".to_owned()]);
        assert_eq!(
            refused(headers, ""),
            "`--trusted-proxy-header` needs `--trusted-proxy`: name your proxy's address or network, such as 10.0.0.0/8."
        );

        let written = refused(
            ConfigOverrides::default(),
            "[serve.trusted_proxies]\nnetworks = [\"10.0.0.0/8\"]\n",
        );
        assert!(
            written.starts_with("[serve.trusted_proxies] networks from ")
                && written.ends_with("does nothing without [serve.trusted_proxies] headers."),
            "{written}"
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

    fn usage_message(arguments: &[&str]) -> String {
        let error = Cli::try_parse_from(arguments).unwrap_err();
        let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();

        Problem::usage(&error, &arguments).message().into_owned()
    }

    #[test]
    fn a_usage_error_shows_what_was_typed_without_control_characters() {
        for (typed, shown) in [
            (r"App\Foo", r"App\Foo"),
            ("Café 'é' \"日本\"", "Café 'é' \"日本\""),
            (
                "a\n\u{1b}[31m\u{202e}b\u{2066}",
                r"a\n\u{1b}[31m\u{202e}b\u{2066}",
            ),
        ] {
            assert_eq!(
                usage_message(&["ripht", "serve", "--child-entry", typed]),
                format!(
                    r"invalid value '{shown}' for '--child-entry <CLASS::METHOD>' (invalid --child-entry `{shown}`: expected Class::method or Namespace\Class::method)"
                )
            );
        }
    }

    #[test]
    fn a_repeated_flag_and_flags_that_exclude_each_other_are_named() {
        for (arguments, message) in [
            (
                &["ripht", "serve", "--workers", "2", "--workers", "3"][..],
                "`--workers` was given more than once.",
            ),
            (
                &["ripht", "builds", "--json", "--json"],
                "`--json` was given more than once.",
            ),
            (
                &["ripht", "--config", "a", "--config", "b", "builds"],
                "`--config` was given more than once.",
            ),
            (
                &["ripht", "doctor", "--cargo", "--public", "web"],
                "`--cargo` cannot be used with `--public`.",
            ),
            (
                &["ripht", "doctor", "--cargo", "--dev", "--build-store", "b"],
                "`--cargo` cannot be used with `--dev` or `--build-store`.",
            ),
        ] {
            assert_eq!(usage_message(arguments), message);
        }
    }

    #[test]
    fn a_missing_build_names_a_command_this_platform_runs() {
        let command = ["ripht", "use", "8.5"];

        let problem = Problem::not_installed("8.5", "", Path::new("/builds")).next_build(command);

        let message = "PHP build '8.5' is not installed in '/builds'.";
        if cfg!(windows) {
            assert_eq!(
                problem.message(),
                format!(
                    "{message} Run `ripht setup --from <release-dir>` with the directory this Ripht was installed from."
                )
            );
            assert!(problem.next.is_none());
        } else {
            assert_eq!(problem.message(), message);
            assert_eq!(problem.next.unwrap().0, command);
        }
    }

    #[test]
    fn an_unfinished_change_names_its_directory_and_the_command_that_removes_it() {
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
            "error: Ripht cannot finish an interrupted change to your PHP builds.\n  \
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
            "Another Ripht command is changing your PHP builds. Try again when it finishes."
        );
        assert_eq!(problem.debug_detail, None);
    }

    #[test]
    fn the_composer_next_command_quotes_application_paths() {
        let command = ["ripht", "ext", "check", "Cedar Cable"].map(String::from);
        assert!(Cli::try_parse_from(&command).is_ok());
        assert_eq!(shell_text(&command), "ripht ext check 'Cedar Cable'");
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
            let mut problem =
                Problem::reported(CliProblemCode::PhpBuildFailed, "The command stopped.");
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
        assert_eq!(
            String::from_utf8_lossy(&output),
            format!("error: Ripht could not finish the command.\n  {SHOW_CAUSE}\n")
        );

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
