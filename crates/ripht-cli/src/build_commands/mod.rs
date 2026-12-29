//! PHP build management commands on macOS and Linux: `ripht use`,
//! `ripht builds`, `ripht add`, `ripht remove`, `ripht clean`, `ripht setup`,
//! and `ripht build`.
//!
//! Each command opens a [`Session`] backed by the configured [`BuildStore`],
//! performs the store operation, and renders either plain text or a
//! `ripht.cli` `--json` response. `ripht setup` links `~/.ripht/bin/php` to
//! `ripht` (or installs an unpacked release when `--from` is passed).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ripht::Config;
use ripht::advanced::build::{
    BuildCleanMode, BuildPublicationDisposition, BuildPublicationOutcome, BuildStore,
    BuildVerificationMode,
};
use ripht::build::{
    BuildCleanReport, BuildEntry, BuildId, BuildName, BuildSelection, BuildStoreListing,
    BuildVerification, CurrentBuild,
};
use ripht::config::{ConfigError, ConfigOverrides, PhpSelection};
use serde::Serialize;

use crate::build_args::{BuildOptions, SetupArgs, UseArgs};
use crate::bundled::{StoreError, Validator, ensure_php_build, store_failure};
use crate::locations::{
    build_store_path, global_build_store_path, home_problem, resolve_php_config, ripht_home,
    settings_problem,
};
use crate::made_by::{MadeBy, php_branch};
use crate::problem::{
    CliProblemCode, CommandName, JsonProblem, Problem, ProblemCode, ProblemPhase, shell_text,
};
use crate::release::RequestedPhp;
use crate::unusable_build::{UnusableBuild, remove, use_by_default, use_here};
use crate::waiting::announce_store_wait;
use crate::{JsonAlreadyRendered, command_error, emit_json_response, render_problem, write_stdout};

mod add;
mod build;
mod download;
mod selection;

pub(crate) use build::build;
use download::{OldDownloads, clean_downloads};

/// State for one build-management CLI invocation: command label, `--json`
/// output flag, resolved config, and open [`BuildStore`].
pub(crate) struct Session {
    label: CommandName,
    json: bool,
    config: Option<Config>,
    store: BuildStore<Validator>,
}

pub(crate) fn execute(
    label: CommandName,
    options: BuildOptions,
    config_file: Option<&Path>,
    run: impl FnOnce(Session) -> Result<(), Box<dyn Error>>,
) -> Result<ExitCode, Box<dyn Error>> {
    run(Session::open(
        label,
        options.json,
        options.build_store,
        config_file,
        false,
    )?)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn select(
    args: UseArgs,
    config_file: Option<&Path>,
) -> Result<ExitCode, Box<dyn Error>> {
    if args.global && args.options.build_store.is_some() {
        return Err(render_problem(
            args.options.json,
            CommandName::Use,
            Some(ProblemPhase::Config),
            Problem::reported(
                CliProblemCode::GlobalBuildStoreConflict,
                "Remove --build-store when using --global. Set RIPHT_BUILD_STORE or RIPHT_HOME to an absolute directory to change where Ripht keeps its global builds.",
            ),
        ));
    }
    Session::open(
        CommandName::Use,
        args.options.json,
        args.options.build_store,
        config_file,
        args.global,
    )?
    .use_build(args.name.as_deref(), args.global)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn setup(args: SetupArgs) -> Result<(), Box<dyn Error>> {
    if let Some(source) = args.from.as_deref() {
        return crate::setup::install(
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
                render_problem(
                    args.json,
                    CommandName::Setup,
                    Some(ProblemPhase::Config),
                    home_problem(&error),
                )
            })?
            .join("bin"),
    };
    std::fs::create_dir_all(&directory).map_err(|error| {
        render_problem(
            args.json,
            CommandName::Setup,
            Some(ProblemPhase::Link),
            Problem::io(
                CliProblemCode::LinkFailed,
                format!("Ripht couldn't create '{}'.", directory.display()),
                &error,
            ),
        )
    })?;
    link_php(args.json, CommandName::Setup, &directory)
}

#[derive(Serialize)]
struct SetupLinkReport {
    link: PathBuf,
    target: PathBuf,
    created: bool,
}

/// Creates `directory/php` as a symlink to this executable.
///
/// Keeps an existing symlink that already resolves to this binary; refuses and
/// leaves untouched any other `php` binary or symlink already at that path.
fn link_php(json: bool, label: CommandName, directory: &Path) -> Result<(), Box<dyn Error>> {
    let failed = |problem| render_problem(json, label, Some(ProblemPhase::Link), problem);
    let target = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| {
            failed(Problem::io(
                CliProblemCode::LinkFailed,
                "Ripht couldn't find its executable.",
                &error,
            ))
        })?;
    let link = std::path::absolute(directory.join("php")).map_err(|error| {
        failed(Problem::io(
            CliProblemCode::LinkFailed,
            format!("Ripht couldn't open '{}'.", directory.display()),
            &error,
        ))
    })?;
    let created = match std::fs::symlink_metadata(&link) {
        Ok(_) if std::fs::canonicalize(&link).is_ok_and(|resolved| resolved == target) => false,
        Ok(_) => {
            let message = match crate::setup::missing_target(&link) {
                Some(target) => format!(
                    "'{}' links to '{}', which does not exist. Delete that link or choose a directory with --bin.",
                    link.display(),
                    target.display()
                ),
                None => format!(
                    "'{}' already runs another PHP. Choose a directory with --bin.",
                    link.display()
                ),
            };
            return Err(failed(Problem::reported(
                CliProblemCode::LinkExists,
                message,
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(&target, &link).map_err(|error| {
                failed(Problem::io(
                    CliProblemCode::LinkFailed,
                    format!("Ripht couldn't create '{}'.", link.display()),
                    &error,
                ))
            })?;
            true
        }
        Err(error) => {
            return Err(failed(Problem::io(
                CliProblemCode::LinkFailed,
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
            Some(&SetupLinkReport {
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
        label: CommandName,
        json: bool,
        build_store: Option<PathBuf>,
        config_file: Option<&Path>,
        global: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let failed = |problem| render_problem(json, label, Some(ProblemPhase::Config), problem);
        let (config, store_path) = if global {
            let store_path = global_build_store_path()
                .and_then(|store| {
                    store.ok_or_else(|| io::Error::other("Cannot find your home directory."))
                })
                .map_err(|error| failed(home_problem(&error)))?;
            (None, store_path)
        } else {
            let mut overrides = ConfigOverrides::default();
            overrides.build_store = build_store;
            let config = resolve_php_config(Path::new("."), config_file, overrides)
                .map_err(|error| failed(settings_problem(error.as_ref())))?;
            let store_path =
                build_store_path(&config).map_err(|error| failed(home_problem(&error)))?;
            (Some(config), store_path)
        };
        let validator: Validator = ensure_php_build;
        let store = BuildStore::open(&store_path, validator)
            .map_err(|error| store_failure(json, label, &error))?;

        Ok(Self {
            label,
            json,
            config,
            store,
        })
    }

    /// The store, for a change that waits while another command makes one.
    fn store_to_change(&self) -> &BuildStore<Validator> {
        if !self.json {
            announce_store_wait(self.store.root());
        }
        &self.store
    }

    fn error(
        &self,
        code: impl Into<ProblemCode>,
        phase: Option<ProblemPhase>,
        message: String,
    ) -> Box<dyn Error> {
        command_error(self.json, self.label, code, phase, message)
    }

    fn problem(&self, phase: Option<ProblemPhase>, problem: Problem) -> Box<dyn Error> {
        render_problem(self.json, self.label, phase, problem)
    }

    fn parse_name(&self, name: &str) -> Result<BuildName, Box<dyn Error>> {
        BuildName::parse(name)
            .map_err(|error| self.problem(None,
                Problem::reported(CliProblemCode::SelectorInvalid, format!("'{}' is not a valid PHP build name. Use up to 64 letters, numbers, dots, dashes or underscores.", name.escape_default()))
                    .debug(error)
            ))
    }

    fn fail(&self, error: &StoreError) -> Box<dyn Error> {
        match error {
            StoreError::BuildNotFound { name } => {
                let store = self.store.root().to_path_buf();
                self.unusable(name, UnusableBuild::NotInstalled { store })
            }
            _ => store_failure(self.json, self.label, error),
        }
    }

    /// Reports that the build `name`, which this command was asked for, cannot be used.
    fn unusable(&self, name: &BuildName, unusable: UnusableBuild) -> Box<dyn Error> {
        self.problem(
            None,
            match unusable {
                UnusableBuild::NotInstalled { store } => {
                    let problem = Problem::not_installed(name.as_str(), "", &store);
                    let installed = self
                        .store
                        .named_builds()
                        .unwrap_or_default()
                        .into_keys()
                        .map(|name| name.to_string())
                        .collect::<Vec<_>>();
                    if installed.is_empty() {
                        problem
                    } else {
                        problem.advice(format!("Installed: {}.", installed.join(", ")))
                    }
                }
                UnusableBuild::MadeByOlderRipht { php_version } => {
                    Problem::older_build(&php_version).advice("Build it again with this Ripht.")
                }
                UnusableBuild::MadeByNewerRipht { php_version } => {
                    Problem::newer_build(&php_version)
                }
                UnusableBuild::Damaged(cause) => {
                    cause.of_damaged_build(name.as_str()).advice(format!(
                        "Remove it with `{}` and build it again.",
                        shell_text(&remove(self.config.as_ref(), name.as_str()))
                    ))
                }
                UnusableBuild::Unavailable(problem) => *problem,
            },
        )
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
            let error = failure.map(|message| {
                JsonProblem::reported(CliProblemCode::VerificationFailed, message, None)
            });

            emit_json_response(self.label, healthy, Some(data), error)?;

            return if healthy {
                Ok(())
            } else {
                Err(Box::new(JsonAlreadyRendered))
            };
        }

        write_stdout(|stdout| writeln!(stdout, "{text}"))?;

        match failure {
            Some(message) => Err(Box::new(Problem::reported(
                CliProblemCode::VerificationFailed,
                message,
            ))),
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
            .filter(|entry| has_failed_verification(entry))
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
        let made_by = names
            .iter()
            .filter_map(|(name, id)| Some((name, MadeBy::read(&self.store.build_path(id)).ok()?)))
            .collect::<BTreeMap<_, _>>();
        let is_default = |name| {
            default
                .as_ref()
                .is_some_and(|default| &default.name == name)
        };
        let mut lines = names
            .keys()
            .map(|name| {
                let notes = [
                    is_default(name).then_some("default"),
                    match made_by.get(name) {
                        Some(MadeBy::Older { .. }) => Some("made by an older Ripht"),
                        Some(MadeBy::Newer { .. }) => Some("made by a newer Ripht"),
                        Some(MadeBy::Same) | None => None,
                    },
                ];
                match notes.into_iter().flatten().collect::<Vec<_>>().join(", ") {
                    notes if notes.is_empty() => name.to_string(),
                    notes => format!("{name} ({notes})"),
                }
            })
            .collect::<Vec<_>>();
        if lines.is_empty() {
            lines.push(format!(
                "No PHP builds installed in '{}'.",
                self.store.root().display()
            ));
        }
        for (name, made_by) in &made_by {
            if let MadeBy::Older { php_version } = made_by {
                let php = php_branch(php_version);
                lines.push(self.replacement_note(&names, name, &php, is_default(name)));
            }
        }
        let mut text = lines.join("\n");
        if verify {
            text.push_str(&format!("\n{}", list_text(&listing)));
        }
        self.render(
            &BuildListReport::new(&listing, &names, &made_by, default.as_ref()),
            &text,
            failure,
        )
    }

    /// How to get rid of the build `name`, which an older Ripht made: `php`
    /// takes its place in the project and as the default, wherever it is used.
    fn replacement_note(
        &self,
        names: &BTreeMap<BuildName, BuildId>,
        name: &BuildName,
        php: &str,
        is_default: bool,
    ) -> String {
        let config = self.config.as_ref().expect("project session");
        let pin = PhpSelection::resolve(
            config,
            None,
            |pin| Ok::<_, ConfigError>(pin.to_owned()),
            || Ok(None),
        );
        let mut commands = Vec::new();
        if let Ok(PhpSelection::Project { build, .. }) = &pin
            && selection::is_pinned(names, build, name)
        {
            commands.push(use_here(config, php));
        }
        if is_default {
            commands.push(use_by_default(config, php));
        }
        let verb = if commands.is_empty() {
            "Remove"
        } else {
            "Replace"
        };
        // `ripht use` puts the new build under a PHP version's name, and leaves any other name.
        if commands.is_empty() || RequestedPhp::parse(name.as_str()).is_none() {
            commands.push(remove(Some(config), name.as_str()));
        }
        let commands = commands
            .iter()
            .map(|command| shell_text(command))
            .collect::<Vec<_>>()
            .join(" && ");
        format!("{verb} {name} with `{commands}`.")
    }

    /// Reports a generation that was published, or found already published.
    fn render_publication(
        &self,
        outcome: &BuildPublicationOutcome,
        name: &BuildName,
    ) -> Result<(), Box<dyn Error>> {
        let text = match outcome.disposition {
            BuildPublicationDisposition::Published => {
                format!("Installed PHP build {name}.")
            }
            BuildPublicationDisposition::Reused => {
                format!("PHP build {name} is already installed.")
            }
        };

        self.render(
            &PublicationReport {
                name: name.as_str(),
                build_id: outcome.build_id.as_str(),
                disposition: outcome.disposition.code(),
            },
            &text,
            None,
        )
    }

    pub(crate) fn clean(&self, dry_run: bool) -> Result<(), Box<dyn Error>> {
        let report = self
            .store
            .clean(if dry_run {
                BuildCleanMode::DryRun
            } else {
                BuildCleanMode::Apply
            })
            .map_err(|error| self.fail(&error))?;
        let downloads = ripht_home()
            .and_then(|home| home.map_or(Ok(Vec::new()), |home| clean_downloads(&home, dry_run)))
            .map_err(|error| {
                self.problem(
                    None,
                    Problem::io(
                        CliProblemCode::DownloadsUnavailable,
                        "Ripht could not read its downloads.",
                        &error,
                    ),
                )
            })?;

        self.render(
            &CleanReport::new(&report, &downloads),
            &clean_text(&report, &downloads),
            None,
        )
    }
}

fn verification(verify: bool) -> BuildVerificationMode {
    if verify {
        BuildVerificationMode::Full
    } else {
        BuildVerificationMode::Structural
    }
}

/// Whether `--verify` ran on this generation and it did not pass.
fn has_failed_verification(entry: &BuildEntry) -> bool {
    entry
        .verification
        .as_ref()
        .is_some_and(|outcome| *outcome != BuildVerification::Verified)
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum CurrentBuildView<'a> {
    Absent,
    Selected {
        build_id: &'a str,
    },
    Damaged {
        build_id: Option<&'a str>,
        reason: &'a str,
    },
}

impl<'a> CurrentBuildView<'a> {
    fn new(pointer: &'a CurrentBuild) -> Self {
        match pointer {
            CurrentBuild::Absent => Self::Absent,
            CurrentBuild::Selected(generation) => Self::Selected {
                build_id: generation.as_str(),
            },
            CurrentBuild::Damaged { target, reason } => Self::Damaged {
                build_id: target.as_ref().map(|generation| generation.as_str()),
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
struct StoredBuildView<'a> {
    build_id: &'a str,
    path: Cow<'a, str>,
    state: &'static str,
    reason: Option<&'a str>,
    selected: bool,
    verification: Option<VerificationView<'a>>,
}

impl<'a> StoredBuildView<'a> {
    fn new(entry: &'a BuildEntry) -> Self {
        Self {
            build_id: entry.id.as_str(),
            path: entry.path.to_string_lossy(),
            state: entry.state.code(),
            reason: entry.state.reason(),
            selected: entry.selected,
            verification: entry.verification.as_ref().map(VerificationView::new),
        }
    }
}

#[derive(Serialize)]
struct BuildListReport<'a> {
    current: CurrentBuildView<'a>,
    builds: Vec<NamedBuildView<'a>>,
    default: Option<&'a str>,
    stored_builds: Vec<StoredBuildView<'a>>,
    unrecognized: &'a [String],
    pending_transactions: usize,
}

impl<'a> BuildListReport<'a> {
    fn new(
        listing: &'a BuildStoreListing,
        names: &'a BTreeMap<BuildName, BuildId>,
        made_by: &BTreeMap<&BuildName, MadeBy>,
        default: Option<&'a BuildSelection>,
    ) -> Self {
        Self {
            current: CurrentBuildView::new(&listing.current),
            builds: names
                .iter()
                .map(|(name, id)| NamedBuildView {
                    name: name.as_str(),
                    build_id: id.as_str(),
                    made_by_older_ripht: matches!(made_by.get(name), Some(MadeBy::Older { .. })),
                    made_by_newer_ripht: matches!(made_by.get(name), Some(MadeBy::Newer { .. })),
                })
                .collect(),
            default: default.map(|selection| selection.name.as_str()),
            stored_builds: listing.builds.iter().map(StoredBuildView::new).collect(),
            unrecognized: &listing.unrecognized,
            pending_transactions: listing.pending_transactions,
        }
    }
}

#[derive(Serialize)]
struct RemovedBuildReport<'a> {
    name: &'a str,
    build_id: &'a str,
}

#[derive(Serialize)]
struct NamedBuildView<'a> {
    name: &'a str,
    build_id: &'a str,
    made_by_older_ripht: bool,
    made_by_newer_ripht: bool,
}

#[derive(Serialize)]
struct PublicationReport<'a> {
    name: &'a str,
    build_id: &'a str,
    disposition: &'static str,
}

#[derive(Serialize)]
struct KeptBuildView<'a> {
    build_id: &'a str,
    reason: &'static str,
    detail: Option<&'a str>,
}

#[derive(Serialize)]
struct LeftoverView<'a> {
    name: &'a str,
    outcome: &'static str,
    detail: Option<&'a str>,
}

#[derive(Serialize)]
struct CleanReport<'a> {
    dry_run: bool,
    current: CurrentBuildView<'a>,
    removed: Vec<&'a str>,
    kept: Vec<KeptBuildView<'a>>,
    leftovers: Vec<LeftoverView<'a>>,
    pending_transactions: usize,
    downloads: &'a [OldDownloads],
}

impl<'a> CleanReport<'a> {
    fn new(report: &'a BuildCleanReport, downloads: &'a [OldDownloads]) -> Self {
        Self {
            dry_run: report.is_dry_run(),
            current: CurrentBuildView::new(&report.current),
            removed: report
                .removed
                .iter()
                .map(|generation| generation.as_str())
                .collect(),
            kept: report
                .kept
                .iter()
                .map(|kept| KeptBuildView {
                    build_id: kept.build_id.as_str(),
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
                    detail: leftover.outcome.reason(),
                })
                .collect(),
            pending_transactions: report.pending_transactions,
            downloads,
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

fn clean_text(report: &BuildCleanReport, downloads: &[OldDownloads]) -> String {
    let mut lines = Vec::new();
    let retire = if report.is_dry_run() {
        "would remove"
    } else {
        "removed"
    };

    for generation in &report.removed {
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
        let outcome = leftover.outcome.code().replace('_', " ");

        lines.push(match leftover.outcome.reason() {
            Some(detail) => format!("leftover {}: {outcome}: {detail}", leftover.name),
            None => format!("leftover {}: {outcome}", leftover.name),
        });
    }

    if report.pending_transactions > 0 {
        lines.push(format!(
            "pending transactions: {} (a dry run does not resume them)",
            report.pending_transactions
        ));
    }

    lines.extend(
        downloads
            .iter()
            .map(|downloads| downloads.text(report.is_dry_run())),
    );

    if lines.is_empty() {
        lines.push("nothing to clean".to_owned());
    }

    lines.join("\n")
}
