//! Arguments of the `ripht runtime` command group.
//!
//! They parse on every platform, so `ripht --help` is the same everywhere; the
//! commands they drive exist on macOS and Linux only.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(
        dead_code,
        reason = "the runtime commands that read these fields are macOS and Linux only"
    )
)]

use std::path::PathBuf;

use clap::{Args, Subcommand};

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
    pub(crate) runtime_store: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long, global = true)]
    pub(crate) json: bool,
    #[command(subcommand)]
    pub(crate) command: Option<RuntimeCommand>,
}

impl RuntimeArgs {
    /// The `command` field of this invocation's JSON response.
    pub(crate) fn label(&self) -> &'static str {
        self.command
            .as_ref()
            .map_or("runtime", RuntimeCommand::label)
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum RuntimeCommand {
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
    /// Link `DIR/php` to this binary, so `php` runs it as php-cli.
    LinkPhp(LinkPhpArgs),
}

impl RuntimeCommand {
    /// The `command` field of this subcommand's JSON response.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::List(_) => "runtime.list",
            Self::Install(_) => "runtime.install",
            Self::Build(_) => "runtime.build",
            Self::Use(_) => "runtime.use",
            Self::Show(_) => "runtime.show",
            Self::Gc(_) => "runtime.gc",
            Self::LinkPhp(_) => "runtime.link_php",
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct ListArgs {
    /// Also run the structural validator on each ready generation and re-hash its tree.
    #[arg(long)]
    pub(crate) verify: bool,
}

#[derive(Debug, Args)]
pub(crate) struct InstallArgs {
    /// Directory holding a complete runtime generation.
    #[arg(value_name = "PATH")]
    pub(crate) path: PathBuf,
}

// `runtime build` runs no provider. The provider run (`craft`, then
// `dump-license`) has already finished, and these arguments name what it wrote
// and what ran it.
#[derive(Debug, Args)]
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
pub(crate) struct BuildArgs {
    /// Runtime recipe JSON file.
    #[arg(long, value_name = "FILE")]
    pub(crate) recipe: PathBuf,
    /// Worker executable the generation ships.
    #[arg(long, value_name = "PATH")]
    pub(crate) worker: PathBuf,
    /// Directory the provider run wrote: buildroot/, downloads/, source/php-src/.
    #[arg(long, value_name = "DIR", help_heading = "Provider run")]
    pub(crate) provider_output: PathBuf,
    /// Directory the provider's license export wrote.
    #[arg(long, value_name = "DIR", help_heading = "Provider run")]
    pub(crate) license_export: PathBuf,
    /// The Static PHP CLI executable that ran.
    #[arg(long, value_name = "PATH", help_heading = "Provider run")]
    pub(crate) provider: PathBuf,
    /// Provider pin JSON that replaces the reviewed pin; exists only in builds
    /// with the `test-support` feature and is hidden from help so the help
    /// text is the same in every build.
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "FILE", hide = true)]
    pub(crate) provider_pin: Option<PathBuf>,
    /// C compiler the provider run used.
    #[arg(long, value_name = "PATH", help_heading = "Provider run")]
    pub(crate) compiler: PathBuf,
    /// macOS SDK directory the provider run used; macOS runtimes only.
    #[arg(long, value_name = "DIR", help_heading = "Provider run")]
    pub(crate) sdk: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct UseArgs {
    /// Generation id, or a unique prefix of at least 12 hex characters.
    #[arg(value_name = "SELECTOR")]
    pub(crate) selector: String,
}

#[derive(Debug, Args)]
pub(crate) struct ShowArgs {
    /// Generation id, or a unique prefix of at least 12 hex characters; default: current.
    #[arg(value_name = "SELECTOR")]
    pub(crate) selector: Option<String>,
    /// Also run the structural validator on the generation and re-hash its tree.
    #[arg(long)]
    pub(crate) verify: bool,
}

#[derive(Debug, Args)]
pub(crate) struct GcArgs {
    /// Report what would be deleted and change nothing.
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct LinkPhpArgs {
    /// Directory that receives the `php` symlink.
    #[arg(value_name = "DIR")]
    pub(crate) directory: PathBuf,
}
