//! `ripht app pack` and `ripht app unpack`: portable PHP application bundles.
//!
//! On macOS and Linux, `ripht app pack` packages an application directory and
//! its PHP entrypoint into a verified archive without clobbering an existing
//! output file (staging outside the app directory if the output path sits
//! inside it). Every `.git` stays out, and a warning names the packed files that
//! usually hold secrets. `ripht app unpack` extracts that archive into a verified
//! application cache directory and checks integrity when reusing an existing
//! extraction.

use std::path::PathBuf;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Seek, Write},
    path::{self, Path},
};

use clap::{Args, Subcommand};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use ripht::{
    advanced::build::{ApplicationCache, ExtractionDisposition},
    build::{
        ApplicationBundleBuilder, ApplicationBundleError, ApplicationBundleLimits,
        TreeIdentityError,
    },
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tempfile::NamedTempFile;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::problem::{CliProblemCode, Problem};

#[derive(Debug, Subcommand)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "application bundles require macOS or Linux")
)]
pub(crate) enum AppCommand {
    /// Package a PHP application directory.
    Pack(PackArgs),
    /// Extract a bundle into an application cache.
    Unpack(UnpackArgs),
}

#[derive(Debug, Args)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "application bundles require macOS or Linux")
)]
pub(crate) struct PackArgs {
    /// Application directory to package.
    #[arg(value_name = "APP")]
    app: PathBuf,
    /// Destination archive. It must not already exist.
    #[arg(long, value_name = "FILE")]
    output: PathBuf,
    /// PHP entrypoint relative to APP.
    #[arg(long, default_value = "public/index.php", value_name = "PATH")]
    entrypoint: String,
}

#[derive(Debug, Args)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "application bundles require macOS or Linux")
)]
pub(crate) struct UnpackArgs {
    /// Bundle archive to extract.
    #[arg(value_name = "FILE")]
    file: PathBuf,
    /// Directory that receives the extracted application.
    #[arg(long, value_name = "DIR")]
    cache: PathBuf,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
const BUNDLE_LIMITS: ApplicationBundleLimits = ApplicationBundleLimits {
    max_entries: 100_000,
    max_depth: 32,
    max_file_bytes: 256 << 20,
    max_total_bytes: 2 << 30,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl AppCommand {
    pub(crate) fn execute(self) -> Result<(), Box<Problem>> {
        match self {
            Self::Pack(args) => pack(args),
            Self::Unpack(args) => unpack(args),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn pack(args: PackArgs) -> Result<(), Box<Problem>> {
    let app =
        fs::canonicalize(&args.app).map_err(|error| open_problem("open", &args.app, &error))?;
    match fs::symlink_metadata(&args.output) {
        Ok(_) => {
            return Err(Box::new(Problem::reported(
                CliProblemCode::AppFailed,
                format!(
                    "{} already exists. Choose another output file.",
                    args.output.display()
                ),
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(open_problem("inspect", &args.output, &error));
        }
    }

    let output_parent = args
        .output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let output_parent = fs::canonicalize(output_parent)
        .map_err(|error| open_problem("open", output_parent, &error))?;
    let refused = |error| bundle_problem("pack", &args.app, &error);

    let inside_app = output_parent.starts_with(&app);
    let SpecialFiles { git, secrets } = SpecialFiles::in_application(&app)?;
    let builder = git.into_iter().fold(
        ApplicationBundleBuilder::new(app, args.entrypoint, BUNDLE_LIMITS),
        ApplicationBundleBuilder::exclude,
    );
    // Keep the staged archive out of the source tree until scanning is complete.
    let prepared = if inside_app {
        let mut scratch =
            tempfile::tempfile().map_err(|error| open_problem("create", &args.output, &error))?;
        let bundle = builder
            .write_to(BufWriter::new(&mut scratch))
            .map_err(refused)?;
        scratch
            .rewind()
            .map_err(|error| open_problem("read", &args.output, &error))?;
        Some((scratch, bundle))
    } else {
        None
    };

    let mut staged = NamedTempFile::new_in(&output_parent)
        .map_err(|error| open_problem("create", &args.output, &error))?;
    let bundle = if let Some((mut scratch, bundle)) = prepared {
        io::copy(&mut scratch, staged.as_file_mut())
            .map_err(|error| open_problem("write", &args.output, &error))?;
        bundle
    } else {
        builder
            .write_to(BufWriter::new(staged.as_file_mut()))
            .map_err(refused)?
    };
    staged
        .as_file()
        .sync_all()
        .map_err(|error| open_problem("save", &args.output, &error))?;

    staged
        .persist_noclobber(&args.output)
        .map_err(|error| open_problem("save", &args.output, &error.error))?;
    if !secrets.is_empty() {
        let _ = writeln!(
            io::stderr().lock(),
            "Warning: '{}' holds files that usually contain secrets: {}. Anyone who has the archive can read them.",
            args.output.display(),
            secrets.join(", ")
        );
    }
    crate::write_stdout(|stdout| {
        writeln!(
            stdout,
            "packed: {} ({})",
            args.output.display(),
            bundle.id()
        )
    })
    .map_err(|error| stdout_problem(&error))?;
    Ok(())
}

/// Paths in an application, relative to it, that packing treats specially.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Default)]
struct SpecialFiles {
    /// Every `.git`, which stays out of the archive.
    git: Vec<String>,
    /// Files that usually hold secrets, sorted.
    secrets: Vec<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl SpecialFiles {
    fn in_application(app: &Path) -> Result<Self, Box<Problem>> {
        let mut noticed = Self::default();
        let mut pending = vec![app.to_path_buf()];

        while let Some(directory) = pending.pop() {
            let unreadable = |error| open_problem("read", &directory, &error);

            for entry in fs::read_dir(&directory).map_err(unreadable)? {
                let entry = entry.map_err(unreadable)?;
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let relative = || {
                    let path = path.strip_prefix(app).unwrap_or(&path);
                    path.to_string_lossy().into_owned()
                };

                if name == ".git" {
                    noticed.git.push(relative());
                } else if entry.file_type().map_err(unreadable)?.is_dir() {
                    pending.push(path);
                } else if holds_secrets(&directory, &name) {
                    noticed.secrets.push(relative());
                }
            }
        }

        noticed.secrets.sort();
        Ok(noticed)
    }
}

/// Whether the file `name` in `directory` usually holds secrets, by the rule
/// that `ripht::build::AppEmbedder` documents.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn holds_secrets(directory: &Path, name: &str) -> bool {
    match name {
        ".env" => true,
        "auth.json" => directory.join("composer.json").is_file(),
        _ => name.starts_with(".env.") && !name.ends_with(".example") && !name.ends_with(".dist"),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn unpack(args: UnpackArgs) -> Result<(), Box<Problem>> {
    let archive =
        File::open(&args.file).map_err(|error| open_problem("open", &args.file, &error))?;
    let cache_root =
        path::absolute(&args.cache).map_err(|error| open_problem("open", &args.cache, &error))?;
    let refused = |error| bundle_problem("unpack", &args.file, &error);
    let cache = ApplicationCache::open(cache_root, BUNDLE_LIMITS).map_err(refused)?;
    let (application, manifest) = cache
        .extract_with_manifest(BufReader::new(archive))
        .map_err(refused)?;

    if application.disposition() == ExtractionDisposition::Reused {
        cache
            .ensure_valid(application.id(), &manifest)
            .map_err(|error| changed_problem(application.root(), &error))?;
    }

    crate::write_stdout(|stdout| {
        writeln!(stdout, "root: {}", application.root().display())?;
        writeln!(stdout, "entrypoint: {}", manifest.entrypoint())
    })
    .map_err(|error| stdout_problem(&error))?;
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn stdout_problem(error: &io::Error) -> Box<Problem> {
    Box::new(Problem::io(
        CliProblemCode::AppFailed,
        "Ripht could not write the application report.",
        error,
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_problem(action: &str, path: &Path, error: &io::Error) -> Box<Problem> {
    Box::new(Problem::io(
        CliProblemCode::AppFailed,
        format!("Ripht could not {action} '{}'.", path.display()),
        error,
    ))
}

/// Reports why Ripht could not `action` the application or archive at `path`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn bundle_problem(action: &str, path: &Path, error: &ApplicationBundleError) -> Box<Problem> {
    let advice = match error {
        ApplicationBundleError::Io {
            operation,
            path,
            source,
        } => return open_problem(operation, path, source),
        ApplicationBundleError::CacheRoot { path, source } => {
            return open_problem("open", path, source);
        }
        ApplicationBundleError::InvalidEntrypoint { .. }
        | ApplicationBundleError::EntrypointMissing { .. }
            if action == "pack" =>
        {
            " Name a PHP file inside the application with --entrypoint."
        }
        ApplicationBundleError::CacheRootUntrusted { .. }
        | ApplicationBundleError::CacheEntryUntrusted { .. }
        | ApplicationBundleError::NoUsableCacheRoot { .. } => {
            " Choose a private directory you can write to with --cache."
        }
        ApplicationBundleError::Tree(
            TreeIdentityError::ArchiveRead(_)
            | TreeIdentityError::TruncatedEntry { .. }
            | TreeIdentityError::MissingTerminator
            | TreeIdentityError::LeadingMemberMissing { .. },
        ) => " Check that the file is a complete archive from `ripht app pack`.",
        _ => "",
    };

    Box::new(Problem::reported(
        CliProblemCode::AppFailed,
        format!(
            "Ripht could not {action} '{}': {error}.{advice}",
            path.display()
        ),
    ))
}

/// Reports that the application unpacked in `root` is not the archive's any more.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn changed_problem(root: &Path, error: &ApplicationBundleError) -> Box<Problem> {
    let cause = match error {
        ApplicationBundleError::Tree(TreeIdentityError::DigestMismatch { .. }) => String::new(),
        error => format!(": {error}"),
    };

    Box::new(Problem::reported(
        CliProblemCode::AppFailed,
        format!(
            "The files in '{}' are not the ones Ripht unpacked{cause}. Choose a fresh directory with --cache.",
            root.display()
        ),
    ))
}
