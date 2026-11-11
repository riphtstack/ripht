//! The `ripht runtime` command group.
//!
//! Every rule about generations, selectors, leases, and collection lives in
//! `RuntimeStore`. This module takes the store root from configuration, runs
//! the parsed command, and renders the typed results as text or as `ripht.cli`
//! JSON.

use std::borrow::Cow;
use std::error::Error;
use std::path::{Path, PathBuf};

use ripht::advanced::build::{
    RuntimeGcOptions, RuntimePublicationDisposition, RuntimePublicationOutcome,
    RuntimePublicationStoreError, RuntimeStore, RuntimeStoreError, RuntimeVerification,
};
use ripht::advanced::runtime::{RuntimeBundle, RuntimeBundleError};
use ripht::build::{
    RuntimeCurrentPointer, RuntimeGcKeepReason, RuntimeGcLeftoverOutcome, RuntimeGcReport,
    RuntimeGenerationEntry, RuntimeGenerationSelector, RuntimeGenerationState,
    RuntimeGenerationVerification, RuntimeSelectDisposition, RuntimeStoreListing,
};
use ripht::config::ConfigOverrides;
use ripht::runtime::RuntimeProfileMetadata;
use serde::Serialize;

use crate::host_commands::{profile_message, resolve_config};
use crate::runtime_args::{RuntimeArgs, RuntimeCommand};
use crate::{CliResponseError, JsonAlreadyRendered, command_error, emit_json_response};

mod build;

type StoreError = RuntimeStoreError<RuntimeBundleError>;
type Validator = fn(&Path) -> Result<(), RuntimeBundleError>;

/// The structural check every generation must pass: it loads as a runtime bundle.
fn load_bundle(path: &Path) -> Result<(), RuntimeBundleError> {
    RuntimeBundle::load(path).map(|_| ())
}

/// One invocation: its JSON command name, its output mode, and its store.
struct Session {
    label: &'static str,
    json: bool,
    store: RuntimeStore<Validator>,
}

pub(crate) fn execute(args: RuntimeArgs, config_file: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let label = args.label();
    let RuntimeArgs {
        runtime_store,
        json,
        command,
    } = args;
    // A link needs no store.
    if let Some(RuntimeCommand::LinkPhp(args)) = &command {
        return link_php(json, label, &args.directory);
    }
    let session = Session::open(label, json, runtime_store, config_file)?;

    match command {
        None => session.show(None, false),
        Some(RuntimeCommand::List(args)) => session.list(args.verify),
        Some(RuntimeCommand::Install(args)) => session.install(&args.path),
        Some(RuntimeCommand::Build(args)) => session.build(&args),
        Some(RuntimeCommand::Use(args)) => session.select(&args.selector),
        Some(RuntimeCommand::Show(args)) => session.show(args.selector.as_deref(), args.verify),
        Some(RuntimeCommand::Gc(args)) => session.gc(args.dry_run),
        Some(RuntimeCommand::LinkPhp(_)) => unreachable!("linked before the store opens"),
    }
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
    let failed = |code, message: String| command_error(json, label, code, Some("link"), message);
    let target = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| {
            failed(
                "link_failed",
                format!("cannot resolve this binary: {error}"),
            )
        })?;
    let link = std::path::absolute(directory.join("php")).map_err(|error| {
        failed(
            "link_failed",
            format!("cannot resolve {}: {error}", directory.display()),
        )
    })?;

    let created = match std::fs::symlink_metadata(&link) {
        Ok(_) if std::fs::canonicalize(&link).is_ok_and(|resolved| resolved == target) => false,
        // A link left by an earlier binary that has since moved.
        Ok(metadata) if metadata.file_type().is_symlink() && !link.exists() => {
            std::fs::remove_file(&link)
                .and_then(|()| std::os::unix::fs::symlink(&target, &link))
                .map_err(|error| {
                    failed(
                        "link_failed",
                        format!("cannot relink {}: {error}", link.display()),
                    )
                })?;
            true
        }
        Ok(_) => {
            return Err(failed(
                "link_exists",
                format!(
                    "{} exists and does not run {}",
                    link.display(),
                    target.display()
                ),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(&target, &link).map_err(|error| {
                failed(
                    "link_failed",
                    format!("cannot link {}: {error}", link.display()),
                )
            })?;
            true
        }
        Err(error) => {
            return Err(failed(
                "link_failed",
                format!("cannot read {}: {error}", link.display()),
            ));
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
        println!("{text}");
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
    ) -> Result<Self, Box<dyn Error>> {
        let invalid_config =
            |message: String| command_error(json, label, "config_invalid", Some("config"), message);
        let app_root = std::env::current_dir().map_err(|error| {
            invalid_config(format!("cannot read the working directory: {error}"))
        })?;
        let config = resolve_config(
            &app_root,
            config_file,
            ConfigOverrides {
                runtime_store,
                ..ConfigOverrides::default()
            },
        )
        .map_err(|error| invalid_config(error.to_string()))?;
        let validator: Validator = load_bundle;
        let store = RuntimeStore::open(config.runtime_store_path(), validator)
            .map_err(|error| store_failure(json, label, &error))?;

        Ok(Self { label, json, store })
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
            let error = failure.map(|message| CliResponseError {
                code: "verification_failed",
                message,
                phase: None,
            });

            emit_json_response(self.label, healthy, Some(data), error)?;

            return if healthy {
                Ok(())
            } else {
                Err(Box::new(JsonAlreadyRendered))
            };
        }

        println!("{text}");

        match failure {
            Some(message) => Err(message.into()),
            None => Ok(()),
        }
    }

    fn list(&self, verify: bool) -> Result<(), Box<dyn Error>> {
        let listing = self
            .store
            .list(verification(verify))
            .map_err(|error| self.fail(&error))?;
        let failed = listing
            .generations
            .iter()
            .filter(|entry| failed_verification(entry))
            .count();
        let failure = (failed > 0).then(|| {
            format!(
                "{failed} of {} runtime generations failed verification",
                listing.generations.len()
            )
        });

        self.render(&ListData::new(&listing), &list_text(&listing), failure)
    }

    fn install(&self, source: &Path) -> Result<(), Box<dyn Error>> {
        let outcome = self
            .store
            .install(source, None)
            .map_err(|error| self.fail(&error))?;

        self.render_publication(&outcome, "installed")
    }

    /// Reports a generation that was published, or found already published.
    fn render_publication(
        &self,
        outcome: &RuntimePublicationOutcome,
        past_tense: &str,
    ) -> Result<(), Box<dyn Error>> {
        let (disposition, text) = match outcome.disposition {
            RuntimePublicationDisposition::Published => {
                ("published", format!("{past_tense} {}", outcome.generation))
            }
            RuntimePublicationDisposition::Reused => (
                "reused",
                format!("already {past_tense} {}", outcome.generation),
            ),
        };

        self.render(
            &PublicationData {
                generation: outcome.generation.as_str(),
                disposition,
            },
            &text,
            None,
        )
    }

    fn select(&self, selector: &str) -> Result<(), Box<dyn Error>> {
        let selector = self.parse_selector(selector)?;
        let outcome = self
            .store
            .select(&selector)
            .map_err(|error| self.fail(&error))?;
        let switched = outcome.disposition == RuntimeSelectDisposition::Switched;
        let mut text = if switched {
            format!("current: {}", outcome.generation)
        } else {
            format!("already current: {}", outcome.generation)
        };

        if switched && outcome.previous != RuntimeCurrentPointer::Absent {
            text.push_str(&format!("\nprevious: {}", pointer_text(&outcome.previous)));
        }

        self.render(
            &UseData {
                generation: outcome.generation.as_str(),
                previous: PointerView::new(&outcome.previous),
                switched,
            },
            &text,
            None,
        )
    }

    /// Shows one generation and, when it is ready, its runtime profile.
    fn show(&self, selector: Option<&str>, verify: bool) -> Result<(), Box<dyn Error>> {
        let selector = match selector {
            Some(text) => self.parse_selector(text)?,
            None => self.current_selector()?,
        };
        let entry = self
            .store
            .show(&selector, verification(verify))
            .map_err(|error| self.fail(&error))?;
        let bundle = match entry.state {
            RuntimeGenerationState::Ready => Some(
                RuntimeBundle::load(&entry.path)
                    .map_err(|error| self.load_failure(&error.to_string()))?,
            ),
            RuntimeGenerationState::Publishing | RuntimeGenerationState::Damaged { .. } => None,
        };
        let profile = bundle.as_ref().map(RuntimeBundle::metadata);
        let failure = failed_verification(&entry)
            .then(|| format!("runtime generation {} failed verification", entry.id));

        self.render(
            &ShowData {
                generation: GenerationView::new(&entry),
                profile,
            },
            &show_text(&entry, profile),
            failure,
        )
    }

    fn gc(&self, dry_run: bool) -> Result<(), Box<dyn Error>> {
        let report = self
            .store
            .gc(RuntimeGcOptions { dry_run })
            .map_err(|error| self.fail(&error))?;

        self.render(&GcData::new(&report), &gc_text(&report), None)
    }

    fn parse_selector(&self, text: &str) -> Result<RuntimeGenerationSelector, Box<dyn Error>> {
        RuntimeGenerationSelector::parse(text)
            .map_err(|error| self.fail(&StoreError::Selector(error)))
    }

    /// The selector for the generation `current` names.
    fn current_selector(&self) -> Result<RuntimeGenerationSelector, Box<dyn Error>> {
        let listing = self
            .store
            .list(RuntimeVerification::Structural)
            .map_err(|error| self.fail(&error))?;

        match &listing.current {
            RuntimeCurrentPointer::Selected(generation) => {
                Ok(RuntimeGenerationSelector::from(generation))
            }
            RuntimeCurrentPointer::Absent => {
                Err(self.load_failure("the runtime store has no current generation"))
            }
            RuntimeCurrentPointer::Damaged { reason, .. } => {
                Err(self.load_failure(&format!("the current pointer is unusable: {reason}")))
            }
        }
    }

    fn load_failure(&self, message: &str) -> Box<dyn Error> {
        command_error(
            self.json,
            self.label,
            "runtime_load_failed",
            None,
            message.to_owned(),
        )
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
fn failed_verification(entry: &RuntimeGenerationEntry) -> bool {
    entry
        .verification
        .as_ref()
        .is_some_and(|outcome| *outcome != RuntimeGenerationVerification::Verified)
}

/// Renders a store failure as the command's error, with a stable code.
fn store_failure(json: bool, label: &'static str, error: &StoreError) -> Box<dyn Error> {
    let (code, message) = match error {
        RuntimeStoreError::Storage(RuntimePublicationStoreError::PublisherBusy { .. }) => {
            ("store_busy", error.to_string())
        }
        RuntimeStoreError::Storage(_) => ("store_failed", error.to_string()),
        RuntimeStoreError::Validation { .. } => ("runtime_invalid", error.to_string()),
        #[cfg(unix)]
        RuntimeStoreError::Identity { .. } => ("runtime_tree_invalid", error.to_string()),
        RuntimeStoreError::Digest(_) => ("runtime_tree_invalid", error.to_string()),
        RuntimeStoreError::Selector(_) => ("selector_invalid", error.to_string()),
        RuntimeStoreError::NotFound { .. } | RuntimeStoreError::GenerationMissing { .. } => {
            ("runtime_not_found", error.to_string())
        }
        RuntimeStoreError::Ambiguous { candidates, .. } => (
            "selector_ambiguous",
            format!(
                "{error}: {}",
                candidates
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        RuntimeStoreError::GenerationNotReady { .. } => ("runtime_not_ready", error.to_string()),
        RuntimeStoreError::IdentityMismatch { .. } => {
            ("runtime_identity_mismatch", error.to_string())
        }
        RuntimeStoreError::NoCurrentGeneration | RuntimeStoreError::CurrentUnusable { .. } => {
            ("current_unusable", error.to_string())
        }
        RuntimeStoreError::LeaseContended => ("store_busy", error.to_string()),
        RuntimeStoreError::NetworkFilesystem { .. } => ("store_unsupported", error.to_string()),
        _ => ("store_failed", error.to_string()),
    };

    command_error(json, label, code, None, message)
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
    fn new(pointer: &'a RuntimeCurrentPointer) -> Self {
        match pointer {
            RuntimeCurrentPointer::Absent => Self::Absent,
            RuntimeCurrentPointer::Selected(generation) => Self::Selected {
                generation: generation.as_str(),
            },
            RuntimeCurrentPointer::Damaged { target, reason } => Self::Damaged {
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
    fn new(verification: &'a RuntimeGenerationVerification) -> Self {
        match verification {
            RuntimeGenerationVerification::Verified => Self::Verified,
            RuntimeGenerationVerification::IdentityMismatch { actual } => Self::IdentityMismatch {
                actual: actual.as_str(),
            },
            RuntimeGenerationVerification::Invalid { reason } => Self::Invalid { reason },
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
    fn new(entry: &'a RuntimeGenerationEntry) -> Self {
        let (state, reason) = match &entry.state {
            RuntimeGenerationState::Ready => ("ready", None),
            RuntimeGenerationState::Publishing => ("publishing", None),
            RuntimeGenerationState::Damaged { reason } => ("damaged", Some(reason.as_str())),
        };

        Self {
            id: entry.id.as_str(),
            path: entry.path.to_string_lossy(),
            state,
            reason,
            selected: entry.selected,
            verification: entry.verification.as_ref().map(VerificationView::new),
        }
    }
}

#[derive(Serialize)]
struct ListData<'a> {
    current: PointerView<'a>,
    generations: Vec<GenerationView<'a>>,
    unrecognized: &'a [String],
    pending_transactions: usize,
}

impl<'a> ListData<'a> {
    fn new(listing: &'a RuntimeStoreListing) -> Self {
        Self {
            current: PointerView::new(&listing.current),
            generations: listing
                .generations
                .iter()
                .map(GenerationView::new)
                .collect(),
            unrecognized: &listing.unrecognized,
            pending_transactions: listing.pending_transactions,
        }
    }
}

#[derive(Serialize)]
struct ShowData<'a> {
    generation: GenerationView<'a>,
    profile: Option<&'a RuntimeProfileMetadata>,
}

#[derive(Serialize)]
struct PublicationData<'a> {
    generation: &'a str,
    disposition: &'static str,
}

#[derive(Serialize)]
struct UseData<'a> {
    generation: &'a str,
    previous: PointerView<'a>,
    switched: bool,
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
                .map(|kept| {
                    let (reason, detail) = keep_reason(&kept.reason);

                    KeptView {
                        generation: kept.generation.as_str(),
                        reason,
                        detail,
                    }
                })
                .collect(),
            leftovers: report
                .leftovers
                .iter()
                .map(|leftover| LeftoverView {
                    name: &leftover.name,
                    outcome: leftover_outcome(leftover.outcome),
                })
                .collect(),
            pending_transactions: report.pending_transactions,
        }
    }
}

fn keep_reason(reason: &RuntimeGcKeepReason) -> (&'static str, Option<&str>) {
    match reason {
        RuntimeGcKeepReason::Current => ("current", None),
        RuntimeGcKeepReason::Leased => ("leased", None),
        RuntimeGcKeepReason::Unsafe { reason } => ("unsafe", Some(reason.as_str())),
    }
}

fn leftover_outcome(outcome: RuntimeGcLeftoverOutcome) -> &'static str {
    match outcome {
        RuntimeGcLeftoverOutcome::Removed => "removed",
        RuntimeGcLeftoverOutcome::WouldRemove => "would_remove",
        RuntimeGcLeftoverOutcome::Leased => "leased",
    }
}

fn pointer_text(pointer: &RuntimeCurrentPointer) -> String {
    match pointer {
        RuntimeCurrentPointer::Absent => "none".to_owned(),
        RuntimeCurrentPointer::Selected(generation) => generation.to_string(),
        RuntimeCurrentPointer::Damaged {
            target: Some(generation),
            reason,
        } => format!("{generation} (damaged: {reason})"),
        RuntimeCurrentPointer::Damaged {
            target: None,
            reason,
        } => format!("damaged: {reason}"),
    }
}

fn verification_text(verification: &RuntimeGenerationVerification) -> String {
    match verification {
        RuntimeGenerationVerification::Verified => "verified".to_owned(),
        RuntimeGenerationVerification::IdentityMismatch { actual } => {
            format!("identity mismatch (content digest {actual})")
        }
        RuntimeGenerationVerification::Invalid { reason } => format!("invalid: {reason}"),
    }
}

fn list_text(listing: &RuntimeStoreListing) -> String {
    let mut lines = vec![format!("current: {}", pointer_text(&listing.current))];

    for entry in &listing.generations {
        let marker = if entry.selected { '*' } else { ' ' };
        let mut line = format!("{marker} {} {}", entry.id, entry.state);

        if let Some(verification) = &entry.verification {
            line.push_str(&format!(" {}", verification_text(verification)));
        }

        lines.push(line);
    }

    if listing.generations.is_empty() {
        lines.push("no runtime generations".to_owned());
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

fn show_text(entry: &RuntimeGenerationEntry, profile: Option<&RuntimeProfileMetadata>) -> String {
    let mut lines = vec![
        format!("generation: {}", entry.id),
        format!("path: {}", entry.path.display()),
        format!("state: {}", entry.state),
        format!("current: {}", if entry.selected { "yes" } else { "no" }),
    ];

    if let Some(verification) = &entry.verification {
        lines.push(format!("verification: {}", verification_text(verification)));
    }

    if let Some(profile) = profile {
        lines.push(profile_message(profile));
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
        let reason = match keep_reason(&kept.reason) {
            (reason, Some(detail)) => format!("{reason}: {detail}"),
            (reason, None) => reason.to_owned(),
        };

        lines.push(format!("kept {} ({reason})", kept.generation));
    }

    for leftover in &report.leftovers {
        lines.push(format!(
            "leftover {}: {}",
            leftover.name,
            leftover_outcome(leftover.outcome).replace('_', " ")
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
