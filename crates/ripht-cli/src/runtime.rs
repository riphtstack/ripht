//! The `ripht runtime` command group.
//!
//! Every rule about generations, selectors, leases, and collection lives in
//! `RuntimeStore`. This module parses arguments, takes the store root from
//! configuration, and renders the typed results as text or as `ripht.cli` JSON.

use std::borrow::Cow;
use std::error::Error;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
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

use crate::{
    CliResponseError, JsonAlreadyRendered, command_error, emit_json_response, profile_message,
    resolve_config,
};

#[cfg(unix)]
mod build;

/// Manage the PHP runtime generations in a runtime store.
///
/// `--runtime-store` and `--json` are `global = true`, so they are valid before
/// and after the subcommand: `ripht runtime --json show` and
/// `ripht runtime show --json` are the same command. A bare `ripht runtime`
/// takes both flags and is `ripht runtime show` for the current generation, so
/// they cannot live only on the leaves without refusing `ripht runtime --json`.
/// `ripht ext` declares its flags on each leaf and refuses them before the
/// subcommand (`ripht ext --json check` is an error).
#[derive(Debug, Args)]
pub(crate) struct RuntimeArgs {
    /// Runtime store directory.
    #[arg(long, global = true)]
    runtime_store: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<RuntimeCommand>,
}

#[derive(Debug, Subcommand)]
enum RuntimeCommand {
    /// List the runtime generations in the store.
    List(ListArgs),
    /// Publish a prebuilt runtime generation without selecting it.
    Install(InstallArgs),
    /// Build a runtime generation from a recipe and a finished provider run.
    Build(BuildArgs),
    /// Point `current` at a runtime generation.
    Use(UseArgs),
    /// Show one runtime generation, by default the current one.
    Show(ShowArgs),
    /// Delete every generation that is neither current nor in use.
    Gc(GcArgs),
}

impl RuntimeCommand {
    /// The `command` field of this subcommand's JSON response.
    fn label(&self) -> &'static str {
        match self {
            Self::List(_) => "runtime.list",
            Self::Install(_) => "runtime.install",
            Self::Build(_) => "runtime.build",
            Self::Use(_) => "runtime.use",
            Self::Show(_) => "runtime.show",
            Self::Gc(_) => "runtime.gc",
        }
    }
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Also run the structural validator on each ready generation and re-hash its tree.
    #[arg(long)]
    verify: bool,
}

#[derive(Debug, Args)]
struct InstallArgs {
    /// Directory holding a complete runtime generation.
    #[arg(value_name = "PATH")]
    path: PathBuf,
}

// `runtime build` runs no provider. The provider run (`craft`, then
// `dump-license`) has already finished, and these arguments name what it wrote
// and what ran it.
#[derive(Debug, Args)]
#[cfg_attr(not(unix), allow(dead_code))]
#[command(after_help = "\
The recipe is the canonical runtime recipe JSON that `RuntimeRecipe::to_json` \
writes; every generation holds one as ripht-recipe.json. The worker is any \
executable file: Ripht does not produce one, and the command checks that it is \
a non-empty executable, not that it links the generation's own libphp.a.

The provider is never executed. Its SHA-256 must equal the reviewed pin for \
this host, which shows that you hold the reviewed executable and nothing about \
what the provider run did; the provider output is validated on its own.

Nothing is selected: build publishes the generation, then `ripht runtime use` \
selects it. Building the same inputs again reports the existing generation. The \
generation is assembled under the system temporary directory (TMPDIR) before it \
is copied into the store.")]
struct BuildArgs {
    /// Runtime recipe JSON file.
    #[arg(long, value_name = "FILE")]
    recipe: PathBuf,
    /// Worker executable the generation ships.
    #[arg(long, value_name = "PATH")]
    worker: PathBuf,
    /// Directory the provider run wrote: buildroot/, downloads/, source/php-src/.
    #[arg(long, value_name = "DIR", help_heading = "Provider run")]
    provider_output: PathBuf,
    /// Directory the provider's license export wrote.
    #[arg(long, value_name = "DIR", help_heading = "Provider run")]
    license_export: PathBuf,
    /// The Static PHP CLI executable that ran.
    #[arg(long, value_name = "PATH", help_heading = "Provider run")]
    provider: PathBuf,
    /// Provider pin JSON that replaces the reviewed pin; exists only in builds
    /// with the `test-support` feature and is hidden from help so the help
    /// text is the same in every build.
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "FILE", hide = true)]
    provider_pin: Option<PathBuf>,
    /// C compiler the provider run used.
    #[arg(long, value_name = "PATH", help_heading = "Provider run")]
    compiler: PathBuf,
    /// macOS SDK directory the provider run used; macOS runtimes only.
    #[arg(long, value_name = "DIR", help_heading = "Provider run")]
    sdk: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct UseArgs {
    /// Generation id, or a unique prefix of at least 12 hex characters.
    #[arg(value_name = "SELECTOR")]
    selector: String,
}

#[derive(Debug, Args)]
struct ShowArgs {
    /// Generation id, or a unique prefix of at least 12 hex characters; default: current.
    #[arg(value_name = "SELECTOR")]
    selector: Option<String>,
    /// Also run the structural validator on the generation and re-hash its tree.
    #[arg(long)]
    verify: bool,
}

#[derive(Debug, Args)]
struct GcArgs {
    /// Report what would be deleted and change nothing.
    #[arg(long)]
    dry_run: bool,
}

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
    let RuntimeArgs {
        runtime_store,
        json,
        command,
    } = args;
    let label = command.as_ref().map_or("runtime", RuntimeCommand::label);
    let session = Session::open(label, json, runtime_store, config_file)?;

    match command {
        None => session.show(None, false),
        Some(RuntimeCommand::List(args)) => session.list(args.verify),
        Some(RuntimeCommand::Install(args)) => session.install(&args.path),
        Some(RuntimeCommand::Build(args)) => session.build(&args),
        Some(RuntimeCommand::Use(args)) => session.select(&args.selector),
        Some(RuntimeCommand::Show(args)) => session.show(args.selector.as_deref(), args.verify),
        Some(RuntimeCommand::Gc(args)) => session.gc(args.dry_run),
    }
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

    #[cfg(not(unix))]
    fn build(&self, _args: &BuildArgs) -> Result<(), Box<dyn Error>> {
        Err(command_error(
            self.json,
            self.label,
            "unsupported_platform",
            None,
            "runtime build is supported on macOS and Linux only".to_owned(),
        ))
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
