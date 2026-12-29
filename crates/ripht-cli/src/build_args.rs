//! Clap argument definitions for Ripht's PHP build management subcommands:
//! `ripht build`, `ripht use`, `ripht builds`, `ripht add`, `ripht remove`,
//! `ripht clean`, and `ripht setup`.

#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "PHP build management requires macOS or Linux")
)]

use std::path::{Path, PathBuf};

use clap::Args;
use serde::Serialize;

/// Where the active PHP build selection came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SelectionSource {
    Environment,
    Project,
    Global,
    Builtin,
}

/// JSON report emitted by `ripht use --json`.
#[derive(Debug, Serialize)]
pub(crate) struct UseReport<'a> {
    pub(crate) version: &'a str,
    pub(crate) source: SelectionSource,
    pub(crate) build_id: Option<&'a str>,
    pub(crate) file: Option<&'a Path>,
    pub(crate) default: Option<&'a str>,
    /// The build store to name again, where a command without `--build-store`
    /// looks in another one.
    pub(crate) build_store: Option<&'a Path>,
}

#[derive(Debug, Args)]
pub(crate) struct BuildOptions {
    /// Directory containing the installed PHP builds.
    #[arg(long, hide_short_help = true)]
    pub(crate) build_store: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct BuildArgs {
    /// static-php-cli craft.yml file.
    #[arg(value_name = "CRAFT")]
    pub(crate) craft: PathBuf,
    /// Name of this PHP build. Defaults to custom-<PHP version>.
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Select this build after installation.
    #[arg(long = "use")]
    pub(crate) select: bool,
    /// Supported static-php-cli checkout, or its bin/spc executable.
    #[arg(long, value_name = "PATH")]
    pub(crate) spc: Option<PathBuf>,
    /// Build without the system-iconv overlay.
    #[arg(long)]
    pub(crate) no_iconv_overlay: bool,
    #[command(flatten)]
    pub(crate) options: BuildOptions,
}

#[derive(Debug, Args)]
pub(crate) struct UseArgs {
    /// PHP branch, exact version, or installed build name.
    #[arg(value_name = "PHP")]
    pub(crate) name: Option<String>,
    /// Change the default across projects.
    #[arg(long, requires = "name")]
    pub(crate) global: bool,
    #[command(flatten)]
    pub(crate) options: BuildOptions,
}

#[derive(Debug, Args)]
pub(crate) struct BuildsArgs {
    /// Verify the files of every installed build.
    #[arg(long)]
    pub(crate) verify: bool,
    #[command(flatten)]
    pub(crate) options: BuildOptions,
}

#[derive(Debug, Args)]
pub(crate) struct AddArgs {
    /// Tarball or directory containing the PHP build.
    #[arg(value_name = "PATH")]
    pub(crate) path: PathBuf,
    /// Ripht executable linked against the supplied staged PHP build.
    #[arg(long, hide_short_help = true, value_name = "PATH")]
    pub(crate) ripht: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) options: BuildOptions,
}

#[derive(Debug, Args)]
pub(crate) struct RemoveArgs {
    /// Exact name of the PHP build to remove.
    #[arg(value_name = "NAME")]
    pub(crate) name: String,
    #[command(flatten)]
    pub(crate) options: BuildOptions,
}

#[derive(Debug, Args)]
pub(crate) struct CleanArgs {
    /// Show which builds would be removed.
    #[arg(long)]
    pub(crate) dry_run: bool,
    #[command(flatten)]
    pub(crate) options: BuildOptions,
}

#[derive(Debug, Args)]
pub(crate) struct SetupArgs {
    /// Install Ripht and PHP from an unpacked release.
    #[arg(long, value_name = "DIR")]
    pub(crate) from: Option<PathBuf>,
    /// Replace the installed build with the same PHP version.
    #[arg(long, requires = "from")]
    pub(crate) replace_existing: bool,
    /// Directory that should receive the php command (defaults to ~/.ripht/bin).
    #[arg(long, value_name = "DIR")]
    pub(crate) bin: Option<PathBuf>,
    /// Emit machine-readable output.
    #[arg(long)]
    pub(crate) json: bool,
}
