//! PHP build management commands.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ripht::RiphtConfig;
use ripht::advanced::build::{
    BuildStore, BuildStoreError, LINK_PLAN_SCHEMA_VERSION, PhpRelease, RuntimeGcOptions,
    RuntimePublicationDisposition, RuntimePublicationOutcome, RuntimeVerification,
};
use ripht::build::{
    BuildEntry, BuildId, BuildName, BuildSelection, BuildStoreListing, BuildVerification,
    CurrentBuild, RuntimeGcReport,
};
use ripht::config::ConfigOverrides;
use ripht::{PhpBuild, PhpBuildError};
use serde::Serialize;

use crate::host_commands::{
    global_runtime_store_path, home_problem, resolve_php_config, ripht_home, runtime_store_path,
    settings_problem,
};
use crate::problem::{JsonProblem, Problem};
use crate::runtime_args::{BuildOptions, SetupArgs, UseArgs};
use crate::{JsonAlreadyRendered, command_error, emit_json_response, render_problem, write_stdout};

mod add;
mod build;
mod download;
mod selection;
mod setup;

pub(crate) use build::build;

type StoreError = BuildStoreError<PhpBuildError>;
type Validator = fn(&Path) -> Result<(), PhpBuildError>;

/// Whether the generation at `build` was staged by an older Ripht, whose link
/// plan this Ripht refuses.
pub(crate) fn made_by_older_ripht(build: &Path) -> Option<PhpBuildError> {
    PhpBuild::check_link_plan_schema(build).err().filter(|error| {
        matches!(error, PhpBuildError::UnsupportedLinkPlanSchema { found, .. } if *found < LINK_PLAN_SCHEMA_VERSION)
    })
}

/// Points `name` at `replacement` when the build holding it was made by an older
/// Ripht, returning whether the default followed. Any other holder keeps the name.
pub(crate) fn replace_older_build<V, E>(
    store: &BuildStore<V>,
    name: &BuildName,
    replacement: &BuildId,
) -> Result<bool, BuildStoreError<E>>
where
    V: Fn(&Path) -> Result<(), E>,
    E: std::fmt::Display,
{
    match store.named_builds()?.get(name) {
        Some(held) if made_by_older_ripht(&store.generation_path(held)).is_some() => {
            store.replace_name(name, held, replacement)
        }
        _ => Err(BuildStoreError::BuildNameTaken { name: name.clone() }),
    }
}

/// The structural check every generation must pass: it loads as a runtime bundle.
fn load_bundle(path: &Path) -> Result<(), PhpBuildError> {
    PhpBuild::open(path).map(|_| ())
}

/// One invocation: its JSON command name, its output mode, and its store.
pub(crate) struct Session {
    label: &'static str,
    json: bool,
    config: Option<RiphtConfig>,
    store: BuildStore<Validator>,
}

pub(crate) fn execute(
    label: &'static str,
    options: BuildOptions,
    config_file: Option<&Path>,
    run: impl FnOnce(Session) -> Result<(), Box<dyn Error>>,
) -> Result<ExitCode, Box<dyn Error>> {
    run(Session::open(
        label,
        options.json,
        options.runtime_store,
        config_file,
        false,
    )?)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn select(
    args: UseArgs,
    config_file: Option<&Path>,
) -> Result<ExitCode, Box<dyn Error>> {
    if args.global && args.options.runtime_store.is_some() {
        return Err(render_problem(
            args.options.json,
            "use",
            Some("config"),
            Problem::reported(
                "global_runtime_store_conflict",
                "Remove --runtime-store when using --global. Set RIPHT_RUNTIME_STORE or RIPHT_HOME to an absolute directory to change where Ripht keeps its global builds.",
            ),
        ));
    }
    Session::open(
        "use",
        args.options.json,
        args.options.runtime_store,
        config_file,
        args.global,
    )?
    .use_build(args.name.as_deref(), args.global)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn setup(args: SetupArgs) -> Result<(), Box<dyn Error>> {
    if let Some(source) = args.from.as_deref() {
        return setup::install(
            source,
            args.bin.as_deref(),
            args.json,
            args.replace_existing,
        );
    }
    let directory = match args.bin {
        Some(path) => path,
        None => ripht_home()
            .and_then(|home| {
                home.ok_or_else(|| {
                    std::io::Error::other("Cannot find your home directory. Set RIPHT_HOME.")
                })
            })
            .map_err(|error| {
                render_problem(args.json, "setup", Some("config"), home_problem(&error))
            })?
            .join("bin"),
    };
    std::fs::create_dir_all(&directory).map_err(|error| {
        render_problem(
            args.json,
            "setup",
            Some("link"),
            Problem::io(
                "link_failed",
                format!("Ripht couldn't create '{}'.", directory.display()),
                &error,
            ),
        )
    })?;
    link_php(args.json, "setup", &directory)
}

#[derive(Serialize)]
struct PhpLink {
    link: PathBuf,
    target: PathBuf,
    created: bool,
}

/// Makes `directory/php` a symlink to this binary. A link that already
/// resolves to it is kept; any other file there is refused and left alone.
fn link_php(json: bool, label: &'static str, directory: &Path) -> Result<(), Box<dyn Error>> {
    let failed = |problem| render_problem(json, label, Some("link"), problem);
    let target = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| {
            failed(Problem::io(
                "link_failed",
                "Ripht couldn't find its executable.",
                &error,
            ))
        })?;
    let link = std::path::absolute(directory.join("php")).map_err(|error| {
        failed(Problem::io(
            "link_failed",
            format!("Ripht couldn't open '{}'.", directory.display()),
            &error,
        ))
    })?;
    let created = match std::fs::symlink_metadata(&link) {
        Ok(_) if std::fs::canonicalize(&link).is_ok_and(|resolved| resolved == target) => false,
        Ok(_) => {
            return Err(failed(Problem::reported(
                "link_exists",
                format!(
                    "'{}' already runs another PHP. Choose a directory with --bin.",
                    link.display()
                ),
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(&target, &link).map_err(|error| {
                failed(Problem::io(
                    "link_failed",
                    format!("Ripht couldn't create '{}'.", link.display()),
                    &error,
                ))
            })?;
            true
        }
        Err(error) => {
            return Err(failed(Problem::io(
                "link_failed",
                format!("Ripht couldn't read '{}'.", link.display()),
                &error,
            )));
        }
    };

    let text = if created {
        format!("linked {} -> {}", link.display(), target.display())
    } else {
        format!("{} already runs {}", link.display(), target.display())
    };
    if json {
        emit_json_response(
            label,
            true,
            Some(&PhpLink {
                link,
                target,
                created,
            }),
            None,
        )?;
    } else {
        write_stdout(|stdout| writeln!(stdout, "{text}"))?;
    }
    Ok(())
}

impl Session {
    /// Resolves the store root through configuration and opens the store.
    fn open(
        label: &'static str,
        json: bool,
        runtime_store: Option<PathBuf>,
        config_file: Option<&Path>,
        global: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let failed = |problem| render_problem(json, label, Some("config"), problem);
        let (config, store_path) = if global {
            let store_path = global_runtime_store_path()
                .and_then(|store| {
                    store.ok_or_else(|| io::Error::other("Cannot find your home directory."))
                })
                .map_err(|error| failed(home_problem(&error)))?;
            (None, store_path)
        } else {
            let mut overrides = ConfigOverrides::default();
            overrides.runtime_store = runtime_store;
            let config = resolve_php_config(Path::new("."), config_file, overrides)
                .map_err(|error| failed(settings_problem(error.as_ref())))?;
            let store_path =
                runtime_store_path(&config).map_err(|error| failed(home_problem(&error)))?;
            (Some(config), store_path)
        };
        let validator: Validator = load_bundle;
        let store = BuildStore::open(&store_path, validator)
            .map_err(|error| store_failure(json, label, &error))?;

        Ok(Self {
            label,
            json,
            config,
            store,
        })
    }

    fn error(
        &self,
        code: &'static str,
        phase: Option<&'static str>,
        message: String,
    ) -> Box<dyn Error> {
        command_error(self.json, self.label, code, phase, message)
    }

    fn problem(&self, phase: Option<&'static str>, problem: Problem) -> Box<dyn Error> {
        render_problem(self.json, self.label, phase, problem)
    }

    fn parse_name(&self, name: &str) -> Result<BuildName, Box<dyn Error>> {
        BuildName::parse(name)
            .map_err(|error| self.problem(None,
                Problem::reported("selector_invalid", format!("'{}' is not a valid PHP build name. Use up to 64 letters, numbers, dots, dashes or underscores.", name.escape_default()))
                    .debug(error)
            ))
    }

    fn fail(&self, error: &StoreError) -> Box<dyn Error> {
        store_failure(self.json, self.label, error)
    }

    /// Prints `text`, or `data` as a `ripht.cli` response.
    ///
    /// A `failure` is a check the caller asked for that did not pass: the
    /// response carries both the data and the error, and the process exits 1.
    fn render<T: Serialize>(
        &self,
        data: &T,
        text: &str,
        failure: Option<String>,
    ) -> Result<(), Box<dyn Error>> {
        if self.json {
            let healthy = failure.is_none();
            let error =
                failure.map(|message| JsonProblem::reported("verification_failed", message, None));

            emit_json_response(self.label, healthy, Some(data), error)?;

            return if healthy {
                Ok(())
            } else {
                Err(Box::new(JsonAlreadyRendered))
            };
        }

        write_stdout(|stdout| writeln!(stdout, "{text}"))?;

        match failure {
            Some(message) => Err(Box::new(Problem::reported("verification_failed", message))),
            None => Ok(()),
        }
    }

    pub(crate) fn list(&self, verify: bool) -> Result<(), Box<dyn Error>> {
        let listing = self
            .store
            .list(verification(verify))
            .map_err(|error| self.fail(&error))?;
        let failed = listing
            .builds
            .iter()
            .filter(|entry| failed_verification(entry))
            .count();
        let failure = (failed > 0).then(|| {
            format!(
                "{failed} of {} PHP builds failed verification",
                listing.builds.len()
            )
        });

        let names = self
            .store
            .named_builds()
            .map_err(|error| self.fail(&error))?;
        let default = self
            .store
            .default_build()
            .map_err(|error| self.fail(&error))?;
        let older = names
            .iter()
            .filter_map(|(name, id)| {
                made_by_older_ripht(&self.store.generation_path(id)).map(|error| (name, error))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut text = if names.is_empty() {
            "No PHP builds installed.".to_owned()
        } else {
            names
                .keys()
                .map(|name| {
                    let default = default
                        .as_ref()
                        .is_some_and(|default| &default.name == name);
                    match (default, older.contains_key(name)) {
                        (true, true) => format!("{name} (default, made by an older Ripht)"),
                        (true, false) => format!("{name} (default)"),
                        (false, true) => format!("{name} (made by an older Ripht)"),
                        (false, false) => name.to_string(),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        if let Some(PhpBuildError::UnsupportedLinkPlanSchema { php_version, .. }) =
            older.values().next()
        {
            let version = PhpRelease::parse(php_version)
                .map_or_else(|| php_version.clone(), |release| release.branch());
            text.push_str(&format!(
                "\nReplace a build made by an older Ripht with 'ripht use {version}'."
            ));
        }
        if verify {
            text.push_str(&format!("\n{}", list_text(&listing)));
        }
        self.render(
            &ListData::new(&listing, &names, &older, default.as_ref()),
            &text,
            failure,
        )
    }

    /// Reports a generation that was published, or found already published.
    fn render_publication(
        &self,
        outcome: &RuntimePublicationOutcome,
        name: &BuildName,
    ) -> Result<(), Box<dyn Error>> {
        let text = match outcome.disposition {
            RuntimePublicationDisposition::Published => {
                format!("Installed PHP build {name}.")
            }
            RuntimePublicationDisposition::Reused => {
                format!("PHP build {name} is already installed.")
            }
        };

        self.render(
            &PublicationData {
                name: name.as_str(),
                generation: outcome.build_id.as_str(),
                disposition: outcome.disposition.code(),
            },
            &text,
            None,
        )
    }

    pub(crate) fn gc(&self, dry_run: bool) -> Result<(), Box<dyn Error>> {
        let report = self
            .store
            .gc(RuntimeGcOptions { dry_run })
            .map_err(|error| self.fail(&error))?;

        self.render(&GcData::new(&report), &gc_text(&report), None)
    }
}

fn verification(verify: bool) -> RuntimeVerification {
    if verify {
        RuntimeVerification::Full
    } else {
        RuntimeVerification::Structural
    }
}

/// Whether `--verify` ran on this generation and it did not pass.
fn failed_verification(entry: &BuildEntry) -> bool {
    entry
        .verification
        .as_ref()
        .is_some_and(|outcome| *outcome != BuildVerification::Verified)
}

/// Renders a store failure as the command's error, with its stable code.
fn store_failure(json: bool, label: &'static str, error: &StoreError) -> Box<dyn Error> {
    render_problem(json, label, None, Problem::store(error))
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PointerView<'a> {
    Absent,
    Selected {
        generation: &'a str,
    },
    Damaged {
        generation: Option<&'a str>,
        reason: &'a str,
    },
}

impl<'a> PointerView<'a> {
    fn new(pointer: &'a CurrentBuild) -> Self {
        match pointer {
            CurrentBuild::Absent => Self::Absent,
            CurrentBuild::Selected(generation) => Self::Selected {
                generation: generation.as_str(),
            },
            CurrentBuild::Damaged { target, reason } => Self::Damaged {
                generation: target.as_ref().map(|generation| generation.as_str()),
                reason,
            },
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum VerificationView<'a> {
    Verified,
    IdentityMismatch { actual: &'a str },
    Invalid { reason: &'a str },
}

impl<'a> VerificationView<'a> {
    fn new(verification: &'a BuildVerification) -> Self {
        match verification {
            BuildVerification::Verified => Self::Verified,
            BuildVerification::IdentityMismatch { actual } => Self::IdentityMismatch {
                actual: actual.as_str(),
            },
            BuildVerification::Invalid { reason } => Self::Invalid { reason },
        }
    }
}

#[derive(Serialize)]
struct GenerationView<'a> {
    id: &'a str,
    path: Cow<'a, str>,
    state: &'static str,
    reason: Option<&'a str>,
    selected: bool,
    verification: Option<VerificationView<'a>>,
}

impl<'a> GenerationView<'a> {
    fn new(entry: &'a BuildEntry) -> Self {
        Self {
            id: entry.id.as_str(),
            path: entry.path.to_string_lossy(),
            state: entry.state.code(),
            reason: entry.state.reason(),
            selected: entry.selected,
            verification: entry.verification.as_ref().map(VerificationView::new),
        }
    }
}

#[derive(Serialize)]
struct ListData<'a> {
    current: PointerView<'a>,
    builds: Vec<ListedBuild<'a>>,
    default: Option<&'a str>,
    generations: Vec<GenerationView<'a>>,
    unrecognized: &'a [String],
    pending_transactions: usize,
}

impl<'a> ListData<'a> {
    fn new(
        listing: &'a BuildStoreListing,
        names: &'a BTreeMap<BuildName, BuildId>,
        older: &std::collections::BTreeMap<&BuildName, PhpBuildError>,
        default: Option<&'a BuildSelection>,
    ) -> Self {
        Self {
            current: PointerView::new(&listing.current),
            builds: names
                .iter()
                .map(|(name, id)| ListedBuild {
                    name: name.as_str(),
                    generation: id.as_str(),
                    made_by_older_ripht: older.contains_key(name),
                })
                .collect(),
            default: default.map(|selection| selection.name.as_str()),
            generations: listing.builds.iter().map(GenerationView::new).collect(),
            unrecognized: &listing.unrecognized,
            pending_transactions: listing.pending_transactions,
        }
    }
}

#[derive(Serialize)]
struct InstalledBuild<'a> {
    name: &'a str,
    generation: &'a str,
}

#[derive(Serialize)]
struct ListedBuild<'a> {
    name: &'a str,
    generation: &'a str,
    made_by_older_ripht: bool,
}

#[derive(Serialize)]
struct PublicationData<'a> {
    name: &'a str,
    generation: &'a str,
    disposition: &'static str,
}

#[derive(Serialize)]
struct KeptView<'a> {
    generation: &'a str,
    reason: &'static str,
    detail: Option<&'a str>,
}

#[derive(Serialize)]
struct LeftoverView<'a> {
    name: &'a str,
    outcome: &'static str,
}

#[derive(Serialize)]
struct GcData<'a> {
    dry_run: bool,
    current: PointerView<'a>,
    retired: Vec<&'a str>,
    kept: Vec<KeptView<'a>>,
    leftovers: Vec<LeftoverView<'a>>,
    pending_transactions: usize,
}

impl<'a> GcData<'a> {
    fn new(report: &'a RuntimeGcReport) -> Self {
        Self {
            dry_run: report.dry_run,
            current: PointerView::new(&report.current),
            retired: report
                .retired
                .iter()
                .map(|generation| generation.as_str())
                .collect(),
            kept: report
                .kept
                .iter()
                .map(|kept| KeptView {
                    generation: kept.build_id.as_str(),
                    reason: kept.reason.code(),
                    detail: kept.reason.reason(),
                })
                .collect(),
            leftovers: report
                .leftovers
                .iter()
                .map(|leftover| LeftoverView {
                    name: &leftover.name,
                    outcome: leftover.outcome.code(),
                })
                .collect(),
            pending_transactions: report.pending_transactions,
        }
    }
}

fn pointer_text(pointer: &CurrentBuild) -> String {
    match pointer {
        CurrentBuild::Absent => "none".to_owned(),
        CurrentBuild::Selected(generation) => generation.to_string(),
        CurrentBuild::Damaged {
            target: Some(generation),
            reason,
        } => format!("{generation} (damaged: {reason})"),
        CurrentBuild::Damaged {
            target: None,
            reason,
        } => format!("damaged: {reason}"),
    }
}

fn verification_text(verification: &BuildVerification) -> String {
    match verification {
        BuildVerification::Verified => "verified".to_owned(),
        BuildVerification::IdentityMismatch { actual } => {
            format!("identity mismatch (content digest {actual})")
        }
        BuildVerification::Invalid { reason } => format!("invalid: {reason}"),
    }
}

fn list_text(listing: &BuildStoreListing) -> String {
    let mut lines = vec![format!("current: {}", pointer_text(&listing.current))];

    for entry in &listing.builds {
        let marker = if entry.selected { '*' } else { ' ' };
        let mut line = format!("{marker} {} {}", entry.id, entry.state);

        if let Some(verification) = &entry.verification {
            line.push_str(&format!(" {}", verification_text(verification)));
        }

        lines.push(line);
    }

    if listing.builds.is_empty() {
        lines.push("No PHP builds installed.".to_owned());
    }

    for name in &listing.unrecognized {
        lines.push(format!("unrecognized entry: {name}"));
    }

    if listing.pending_transactions > 0 {
        lines.push(format!(
            "pending transactions: {}",
            listing.pending_transactions
        ));
    }

    lines.join("\n")
}

fn gc_text(report: &RuntimeGcReport) -> String {
    let mut lines = Vec::new();
    let retire = if report.dry_run {
        "would retire"
    } else {
        "retired"
    };

    for generation in &report.retired {
        lines.push(format!("{retire} {generation}"));
    }

    for kept in &report.kept {
        let reason = match kept.reason.reason() {
            Some(detail) => format!("{}: {detail}", kept.reason.code()),
            None => kept.reason.code().to_owned(),
        };

        lines.push(format!("kept {} ({reason})", kept.build_id));
    }

    for leftover in &report.leftovers {
        lines.push(format!(
            "leftover {}: {}",
            leftover.name,
            leftover.outcome.code().replace('_', " ")
        ));
    }

    if report.pending_transactions > 0 {
        lines.push(format!(
            "pending transactions: {} (a dry run does not resume them)",
            report.pending_transactions
        ));
    }

    if lines.is_empty() {
        lines.push("nothing to collect".to_owned());
    }

    lines.join("\n")
}
