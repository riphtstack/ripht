use std::path::PathBuf;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::{
    error::Error,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Seek},
    path::{self, Path},
};

use clap::{Args, Subcommand};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use ripht::{
    advanced::build::{ApplicationCache, ExtractionDisposition},
    build::{ApplicationBundleBuilder, ApplicationBundleLimits},
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tempfile::NamedTempFile;

#[derive(Debug, Subcommand)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "application bundles require macOS or Linux")
)]
pub(crate) enum AppCommand {
    /// Package a PHP application directory.
    Build(BuildArgs),
    /// Extract a bundle into an application cache.
    Unpack(UnpackArgs),
}

#[derive(Debug, Args)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "application bundles require macOS or Linux")
)]
pub(crate) struct BuildArgs {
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
    pub(crate) fn execute(self) -> Result<(), Box<dyn Error>> {
        match self {
            Self::Build(args) => build(args),
            Self::Unpack(args) => unpack(args),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn build(args: BuildArgs) -> Result<(), Box<dyn Error>> {
    let app = fs::canonicalize(&args.app)
        .map_err(|error| format!("cannot open application {}: {error}", args.app.display()))?;
    match fs::symlink_metadata(&args.output) {
        Ok(_) => return Err(format!("output already exists: {}", args.output.display()).into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect output {}: {error}", args.output.display()).into());
        }
    }

    let output_parent = args
        .output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let output_parent = fs::canonicalize(output_parent).map_err(|error| {
        format!(
            "cannot open output directory {}: {error}",
            output_parent.display()
        )
    })?;

    let inside_app = output_parent.starts_with(&app);
    let builder = ApplicationBundleBuilder::new(app, args.entrypoint, BUNDLE_LIMITS);
    // Keep the staged archive out of the source tree until scanning is complete.
    let prepared = if inside_app {
        let mut scratch = tempfile::tempfile()
            .map_err(|error| format!("cannot open temporary archive: {error}"))?;
        let bundle = builder.write_to(BufWriter::new(&mut scratch))?;
        scratch
            .rewind()
            .map_err(|error| format!("cannot rewind temporary archive: {error}"))?;
        Some((scratch, bundle))
    } else {
        None
    };

    let mut staged = NamedTempFile::new_in(&output_parent).map_err(|error| {
        format!(
            "cannot stage archive in {}: {error}",
            output_parent.display()
        )
    })?;
    let bundle = if let Some((mut scratch, bundle)) = prepared {
        io::copy(&mut scratch, staged.as_file_mut())
            .map_err(|error| format!("cannot stage archive {}: {error}", args.output.display()))?;
        bundle
    } else {
        builder.write_to(BufWriter::new(staged.as_file_mut()))?
    };
    staged
        .as_file()
        .sync_all()
        .map_err(|error| format!("cannot finish archive {}: {error}", args.output.display()))?;

    staged.persist_noclobber(&args.output).map_err(|error| {
        format!(
            "cannot publish archive {}: {}",
            args.output.display(),
            error.error
        )
    })?;
    println!("built: {} ({})", args.output.display(), bundle.id());
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn unpack(args: UnpackArgs) -> Result<(), Box<dyn Error>> {
    let archive = File::open(&args.file)
        .map_err(|error| format!("cannot open archive {}: {error}", args.file.display()))?;
    let cache_root = path::absolute(&args.cache)
        .map_err(|error| format!("cannot resolve cache {}: {error}", args.cache.display()))?;
    let cache = ApplicationCache::open(cache_root, BUNDLE_LIMITS)?;
    let (application, manifest) = cache
        .extract_with_manifest(BufReader::new(archive))
        .map_err(|error| format!("cannot unpack archive {}: {error}", args.file.display()))?;

    if application.disposition() == ExtractionDisposition::Reused {
        cache.verify(application.id(), &manifest).map_err(|error| {
            format!(
                "cannot reuse cached application {}: {error}; choose a fresh directory with --cache",
                application.root().display()
            )
        })?;
    }

    println!("root: {}", application.root().display());
    println!("entrypoint: {}", manifest.entrypoint());
    Ok(())
}
