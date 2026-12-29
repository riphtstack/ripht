//! Deterministic `ripht` release archives from a built binary and the PHP
//! prefix artifact it links: a gzip tarball for macOS and Linux, zips for
//! Windows.

use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
#[cfg(unix)]
use flate2::{Compression, GzBuilder};
use ripht_build::BuildTree;
#[cfg(unix)]
use ripht_build::RuntimeBuildLock;
#[cfg(unix)]
use ripht_runtime_manifest::RuntimeProfile;
use serde_json::Value;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;

use super::{DynResult, workspace_root};

const REPOSITORY: &str = "https://github.com/riphtstack/ripht";

/// Licenses accepted for the PHP prefix's libraries, as static-php-cli names
/// them. No LGPL library is among them: the LGPL code a release carries is
/// php-src's own, released with its source.
/// `LicenseRef-Public-Domain` is win-iconv's, as `.github/windows-php/spc-overlay`
/// names it.
const ACCEPTED_LICENSES: &[&str] = &[
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "FTL",
    "ICU",
    "IJG",
    "LicenseRef-Public-Domain",
    "MIT",
    "OpenSSL",
    "PHP-3.01",
    "PNG",
    "PostgreSQL",
    "Unlicense",
    "Zlib-Custom",
    "bzip2-1.0.6",
    "curl",
];

/// Libraries whose license static-php-cli calls `Custom`; each text is a
/// permissive BSD, MIT, ISC or X11 license.
const CUSTOM_LICENSED: &[&str] = &[
    "libaom",
    "libcares",
    "libsodium",
    "ncurses",
    "nghttp2",
    "onig",
];

/// What a shipped library's license requires the distribution's documentation
/// to state, by the license static-php-cli names: the IJG License's clause 2
/// and the FreeType License's clause 2.
pub(crate) const REQUIRED_STATEMENTS: &[(&str, &str)] = &[
    (
        "FTL",
        "This software is based in part on the work of the FreeType Team.",
    ),
    (
        "IJG",
        "This software is based in part on the work of the Independent JPEG Group.",
    ),
];

/// The licenses Ripht's own code carries beside MIT: the SPDX id, the phrase
/// a derived file's header names it by, and the tarball file holding its terms.
const PORTION_LICENSES: [(&str, &str, &str); 2] = [
    ("PHP-3.01", "PHP License", "LICENSE-PHP"),
    ("PostgreSQL", "PostgreSQL License", "LICENSE-PostgreSQL"),
];

/// The PHP License 3.01 text, identical in every crate that carries it.
const PHP_LICENSE_TEXT: &str = "crates/ripht-php-sapi/LICENSE-PHP";

/// The licenses of Composer and of the software in its PHAR.
const COMPOSER_LICENSES: &str = "crates/ripht-composer/LICENSES.txt";

/// The file whose header holds the PostgreSQL License notice Ripht carries.
const POSTGRESQL_NOTICE: &str = "crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c";

#[cfg(unix)]
#[derive(Debug, Args)]
pub(crate) struct PackageRelease {
    /// The `ripht` executable to package.
    #[arg(long)]
    binary: PathBuf,

    /// An extracted PHP prefix artifact: `php/`, `licenses/`, `sources/` and
    /// `stage.json`.
    #[arg(long)]
    artifact: PathBuf,

    /// The frozen PHP build built from this artifact and binary.
    #[arg(long)]
    runtime_generation: PathBuf,

    /// The Rust crate notices `cargo about generate` wrote.
    #[arg(long)]
    rust_notices: PathBuf,

    /// New or empty directory that receives the tarball, the released sources
    /// and `SHA256SUMS`.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Debug, Args)]
pub(crate) struct PackageWindowsRelease {
    /// The `ripht.exe` to package.
    #[arg(long)]
    binary: PathBuf,

    /// A downloaded `windows-php-prefix-<branch>` artifact: `lib/`,
    /// `include/`, `licenses/`, `provider-licenses/`, `sources/`, and
    /// `ripht/ripht-recipe.json` and `ripht/build-lock.json`.
    #[arg(long)]
    artifact: PathBuf,

    /// The Rust crate notices `cargo about generate` wrote.
    #[arg(long)]
    rust_notices: PathBuf,

    /// New or empty directory that receives the two zips, the released
    /// sources and `SHA256SUMS`.
    #[arg(long)]
    output: PathBuf,

    /// Directory that holds the PHP build tree while it is assembled;
    /// defaults to the system temporary directory.
    #[arg(long)]
    scratch: Option<PathBuf>,
}

/// What a release names: the crate version, the source commit, the PHP
/// prefix, and Ripht's own licensing.
struct Release {
    version: String,
    commit: String,
    php_version: String,
    platform: &'static str,
    licensing: Licensing,
}

/// Ripht's own licenses at the release commit.
struct Licensing {
    /// Each workspace crate's name and license expression.
    crates: Vec<(String, String)>,
    /// The license texts at the tarball root, by file name.
    texts: Vec<(String, Vec<u8>)>,
    portions: Vec<Portion>,
    /// The licenses of the software in `composer.phar`.
    composer: Vec<u8>,
}

/// A license beside MIT and the files of Ripht's own crates under it.
struct Portion {
    license: &'static str,
    text: &'static str,
    files: Vec<String>,
}

impl Release {
    fn name(&self) -> String {
        format!(
            "ripht-{}-php{}-{}",
            self.version, self.php_version, self.platform
        )
    }

    /// The zip holding the static PHP build prefix a Windows `ripht.exe` links.
    fn prefix_name(&self) -> String {
        format!(
            "ripht-prefix-{}-php{}-{}",
            self.version, self.php_version, self.platform
        )
    }

    fn source_archive(&self) -> String {
        format!("ripht-{}-source.tar.gz", self.version)
    }

    fn is_windows(&self) -> bool {
        self.platform == "windows-x86_64"
    }

    fn archive_kind(&self) -> &'static str {
        if self.is_windows() { "zip" } else { "tarball" }
    }

    fn binary(&self) -> &'static str {
        if self.is_windows() {
            "bin/ripht.exe"
        } else {
            "bin/ripht"
        }
    }

    fn branch(&self) -> &str {
        php_branch(&self.php_version)
    }
}

/// The `major.minor` branch of a PHP version.
pub(crate) fn php_branch(version: &str) -> &str {
    let mut parts = version.splitn(3, '.');
    let major = parts.next().unwrap_or_default();
    let minor = parts.next().unwrap_or_default();
    &version[..major.len() + 1 + minor.len()]
}

/// One tarball entry, in archive order.
enum Entry {
    Directory(String),
    File {
        path: String,
        bytes: Vec<u8>,
        mode: u32,
    },
    /// A file copied from disk as it is read.
    DiskFile {
        path: String,
        source: PathBuf,
        mode: u32,
    },
    #[cfg(unix)]
    Symlink {
        path: String,
        target: String,
    },
}

#[cfg(unix)]
pub(crate) fn run(args: PackageRelease) -> DynResult<()> {
    let workspace = workspace_root()?;
    require_clean_tree(&workspace)?;
    let metadata = cargo_metadata::MetadataCommand::new()
        .manifest_path(workspace.join("Cargo.toml"))
        .no_deps()
        .exec()?;
    let commit = git_output(&workspace, &["rev-parse", "HEAD"])?;
    let timestamp = git_output(&workspace, &["log", "-1", "--format=%ct"])?.parse()?;
    let release = Release {
        version: cli_version(&metadata)?,
        php_version: php_version(&args.artifact.join("php"))?,
        platform: platform(&args.artifact.join("php"))?,
        licensing: licensing(&workspace, &commit, &metadata)?,
        commit,
    };
    require_empty(&args.output)?;

    let sources = source_assets(&args.artifact.join("sources"), &release.php_version)?;
    let binary = fs::read(&args.binary)?;
    let mut entries = entries(
        &release,
        &binary,
        &fs::read(&args.rust_notices)?,
        &args.artifact,
        &sources,
    )?;
    append_generation(
        &mut entries,
        &args.runtime_generation,
        &format!("{}/runtime", release.name()),
    )?;
    validate_generation(&args.runtime_generation, &args.artifact, &release, &binary)?;

    let mut released = vec![(
        format!("{}.tar.gz", release.name()),
        tarball(&entries, timestamp)?,
    )];
    released.extend(sources);
    let mut sums = String::new();
    for (name, bytes) in &released {
        fs::write(args.output.join(name), bytes)?;
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes)));
    }
    fs::write(args.output.join("SHA256SUMS"), &sums)?;

    print!("{sums}");
    Ok(())
}

#[cfg(unix)]
fn entries(
    release: &Release,
    binary: &[u8],
    rust_notices: &[u8],
    artifact: &Path,
    sources: &[(String, Vec<u8>)],
) -> DynResult<Vec<Entry>> {
    let root = release.name();
    let licenses = regular_files(&artifact.join("licenses"))?;
    let summary: Value =
        serde_json::from_slice(&fs::read(artifact.join("licenses/SUMMARY.json"))?)?;
    let stage: Value = serde_json::from_slice(&fs::read(artifact.join("stage.json"))?)?;
    let notice = notice(release, &summary, &stage["build_lock"], &licenses, sources)?;

    let mut entries = notice_entries(
        release,
        &root,
        notice,
        &stage["build_lock"],
        licenses,
        rust_notices,
    )?;
    entries.extend([
        Entry::Directory(format!("{root}/bin/")),
        Entry::Symlink {
            path: format!("{root}/bin/php"),
            target: "ripht".to_string(),
        },
        Entry::File {
            path: format!("{root}/bin/ripht"),
            bytes: binary.to_vec(),
            mode: 0o755,
        },
        Entry::Directory(format!("{root}/lib/")),
        Entry::Directory(format!("{root}/lib/php/")),
        Entry::Directory(format!("{root}/lib/php/extensions/")),
    ]);
    Ok(entries)
}

/// The archive root, Ripht's license texts, NOTICE and `THIRD-PARTY/`: the
/// PHP build's lock and licenses, Composer's licenses, and the Rust crate
/// notices.
fn notice_entries(
    release: &Release,
    root: &str,
    notice: String,
    lock: &Value,
    licenses: Vec<(String, Vec<u8>)>,
    rust_notices: &[u8],
) -> DynResult<Vec<Entry>> {
    let file = |path: String, bytes: Vec<u8>| Entry::File {
        path,
        bytes,
        mode: 0o644,
    };
    let mut entries = vec![Entry::Directory(format!("{root}/"))];
    for (name, bytes) in &release.licensing.texts {
        entries.push(file(format!("{root}/{name}"), bytes.clone()));
    }
    entries.extend([
        file(format!("{root}/NOTICE"), notice.into_bytes()),
        Entry::Directory(format!("{root}/THIRD-PARTY/")),
        Entry::Directory(format!("{root}/THIRD-PARTY/php/")),
        file(
            format!("{root}/THIRD-PARTY/php/BUILD-LOCK.json"),
            serde_json::to_vec_pretty(lock)?,
        ),
    ]);
    for (name, bytes) in licenses {
        entries.push(file(format!("{root}/THIRD-PARTY/php/{name}"), bytes));
    }
    entries.extend([
        file(
            format!("{root}/THIRD-PARTY/composer.txt"),
            release.licensing.composer.clone(),
        ),
        file(
            format!("{root}/THIRD-PARTY/rust.txt"),
            rust_notices.to_vec(),
        ),
    ]);
    Ok(entries)
}

/// Packages a Windows `ripht.exe` and the PHP prefix it links as two zips:
/// `ripht-<v>-php<ver>-windows-x86_64.zip` with `bin/ripht.exe` and the
/// PHP build `runtime/` assembled from the two, and
/// `ripht-prefix-<v>-php<ver>-windows-x86_64.zip` with the prefix's `lib/`,
/// `include/` and `ripht/`, each beside the same notices.
pub(crate) fn run_windows(args: PackageWindowsRelease) -> DynResult<()> {
    let workspace = workspace_root()?;
    require_clean_tree(&workspace)?;
    let metadata = cargo_metadata::MetadataCommand::new()
        .manifest_path(workspace.join("Cargo.toml"))
        .no_deps()
        .exec()?;
    let commit = git_output(&workspace, &["rev-parse", "HEAD"])?;
    let release = Release {
        version: cli_version(&metadata)?,
        php_version: php_version(&args.artifact)?,
        platform: platform(&args.artifact)?,
        licensing: licensing(&workspace, &commit, &metadata)?,
        commit,
    };
    if !release.is_windows() {
        return Err(io::Error::other(format!(
            "{} is a {} prefix, not a Windows one",
            args.artifact.display(),
            release.platform
        ))
        .into());
    }
    require_empty(&args.output)?;
    let scratch = args.scratch.unwrap_or_else(std::env::temp_dir);
    let runtime = runtime_tree(&args.artifact, &args.binary, &scratch)?;

    let sources = source_assets(&args.artifact.join("sources"), &release.php_version)?;
    let licenses = regular_files(&args.artifact.join("licenses"))?;
    let summary: Value =
        serde_json::from_slice(&fs::read(args.artifact.join("licenses/SUMMARY.json"))?)?;
    let lock: Value =
        serde_json::from_slice(&fs::read(args.artifact.join("ripht/build-lock.json"))?)?;
    let notice = notice(&release, &summary, &lock, &licenses, &sources)?;
    let rust_notices = fs::read(&args.rust_notices)?;

    let root = release.name();
    let mut binary = notice_entries(
        &release,
        &root,
        notice.clone(),
        &lock,
        licenses.clone(),
        &rust_notices,
    )?;
    let ripht = fs::read(&args.binary)?;
    binary.extend([
        Entry::Directory(format!("{root}/bin/")),
        Entry::File {
            path: format!("{root}/bin/ripht.exe"),
            bytes: ripht.clone(),
            mode: 0o755,
        },
    ]);
    append_runtime(&mut binary, runtime.path(), &root, &ripht)?;

    let prefix_root = release.prefix_name();
    let mut prefix = notice_entries(
        &release,
        &prefix_root,
        notice,
        &lock,
        licenses,
        &rust_notices,
    )?;
    for directory in ["include", "lib", "ripht"] {
        append_tree(
            &mut prefix,
            &args.artifact.join(directory),
            &format!("{prefix_root}/{directory}"),
        )?;
    }

    let mut released = vec![
        (format!("{root}.zip"), zip(&binary)?),
        (format!("{prefix_root}.zip"), zip(&prefix)?),
    ];
    released.extend(sources);
    let mut sums = String::new();
    for (name, bytes) in &released {
        fs::write(args.output.join(name), bytes)?;
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes)));
    }
    fs::write(args.output.join("SHA256SUMS"), &sums)?;

    print!("{sums}");
    Ok(())
}

/// The PHP build tree `binary` serves from, assembled from the Windows
/// prefix `artifact` in `scratch`. Assembly runs `binary` to check its PHP, so
/// it needs Windows.
#[cfg(windows)]
fn runtime_tree(artifact: &Path, binary: &Path, scratch: &Path) -> DynResult<BuildTree> {
    Ok(BuildTree::from_prefix_artifact(artifact, binary, scratch)?)
}

#[cfg(not(windows))]
fn runtime_tree(_artifact: &Path, _binary: &Path, _scratch: &Path) -> DynResult<BuildTree> {
    Err(io::Error::other(
        "package-windows-release runs on Windows: it assembles runtime/ by running ripht.exe",
    )
    .into())
}

/// Appends the PHP build tree at `tree` as `{root}/runtime`, refusing
/// one whose `worker.exe` is not a copy of `binary`.
fn append_runtime(
    entries: &mut Vec<Entry>,
    tree: &Path,
    root: &str,
    binary: &[u8],
) -> DynResult<()> {
    if fs::read(tree.join("worker.exe"))? != binary {
        return Err(io::Error::other(format!(
            "{} is not a copy of the release's ripht.exe",
            tree.join("worker.exe").display()
        ))
        .into());
    }
    append_tree(entries, tree, &format!("{root}/runtime"))
}

/// Appends `source`'s directories and regular files under `archive_path`, by
/// name.
fn append_tree(entries: &mut Vec<Entry>, source: &Path, archive_path: &str) -> DynResult<()> {
    entries.push(Entry::Directory(format!("{archive_path}/")));
    let mut members = fs::read_dir(source)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    members.sort_unstable();
    for member in members {
        let name = member
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::other(format!("{} has a non-UTF-8 entry", source.display()))
            })?;
        let kind = fs::symlink_metadata(&member)?.file_type();
        if kind.is_dir() {
            append_tree(entries, &member, &format!("{archive_path}/{name}"))?;
        } else if kind.is_file() {
            entries.push(Entry::DiskFile {
                path: format!("{archive_path}/{name}"),
                source: member,
                mode: 0o644,
            });
        } else {
            return Err(
                io::Error::other(format!("{} is not a regular file", member.display())).into(),
            );
        }
    }
    Ok(())
}

/// A deflated zip of `entries` dated 1980-01-01, zip's earliest time, so the
/// same inputs give the same bytes.
fn zip(entries: &[Entry]) -> DynResult<Vec<u8>> {
    let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .large_file(true);
    for entry in entries {
        match entry {
            Entry::Directory(path) => {
                writer.add_directory(path, options.unix_permissions(0o755))?
            }
            Entry::File { path, bytes, mode } => {
                writer.start_file(path, options.unix_permissions(*mode))?;
                writer.write_all(bytes)?;
            }
            Entry::DiskFile { path, source, mode } => {
                writer.start_file(path, options.unix_permissions(*mode))?;
                io::copy(&mut fs::File::open(source)?, &mut writer)?;
            }
            #[cfg(unix)]
            Entry::Symlink { path, .. } => {
                return Err(io::Error::other(format!(
                    "{path} is a symlink, which a zip does not carry"
                ))
                .into());
            }
        }
    }
    Ok(writer.finish()?.into_inner())
}

#[cfg(unix)]
fn validate_generation(
    generation: &Path,
    artifact: &Path,
    release: &Release,
    binary: &[u8],
) -> DynResult<()> {
    let stage: Value = serde_json::from_slice(&fs::read(artifact.join("stage.json"))?)?;
    let lock = RuntimeBuildLock::from_json(&stage["build_lock"].to_string())?;
    let profile =
        RuntimeProfile::from_json(&fs::read_to_string(generation.join("ripht-runtime.json"))?)?;

    if profile.php_version() != release.php_version
        || profile.build_lock_sha256() != lock.sha256()?
    {
        return Err(io::Error::other(format!(
            "{} does not match the PHP version and build lock in {}",
            generation.display(),
            artifact.display(),
        ))
        .into());
    }

    if profile.artifact_digests().worker() != format!("{:x}", Sha256::digest(binary)) {
        return Err(io::Error::other(format!(
            "{} does not use the release binary as its worker",
            generation.display(),
        ))
        .into());
    }

    Ok(())
}

#[cfg(unix)]
fn append_generation(
    entries: &mut Vec<Entry>,
    source: &Path,
    archive_path: &str,
) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    let mode = metadata.mode();

    if mode & 0o222 != 0 || !(metadata.is_dir() || (metadata.is_file() && metadata.nlink() == 1)) {
        return Err(io::Error::other(format!(
            "{} is not a directory or regular file in a frozen generation",
            source.display(),
        )));
    }

    if metadata.is_dir() {
        entries.push(Entry::Directory(format!("{archive_path}/")));
        let mut members = fs::read_dir(source)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        members.sort_unstable();

        for member in members {
            let name = member.to_str().ok_or_else(|| {
                io::Error::other(format!("{} has a non-UTF-8 entry", source.display()))
            })?;
            append_generation(
                entries,
                &source.join(&member),
                &format!("{archive_path}/{name}"),
            )?;
        }
    } else {
        entries.push(Entry::DiskFile {
            path: archive_path.to_string(),
            source: source.to_path_buf(),
            mode: if mode & 0o111 == 0 { 0o644 } else { 0o755 },
        });
    }

    Ok(())
}

/// The regular files of `directory`, by name.
pub(crate) fn regular_files(directory: &Path) -> DynResult<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|name| io::Error::other(format!("license file name {name:?} is not UTF-8")))?;
        if !entry.file_type()?.is_file() {
            return Err(io::Error::other(format!(
                "{} holds {name}, which is not a regular file",
                directory.display()
            ))
            .into());
        }
        files.push((name, fs::read(entry.path())?));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn source_assets(directory: &Path, php_version: &str) -> DynResult<Vec<(String, Vec<u8>)>> {
    let mut sources = regular_files(directory)?;
    for (name, _) in &mut sources {
        if let Some(extension) = name.strip_prefix("php-src.") {
            *name = format!("php-{php_version}.{extension}");
        }
    }
    Ok(sources)
}

/// The NOTICE text: Ripht's own licenses and the files under each, the
/// statements and acknowledgments the shipped licenses ask for, and a source
/// and relink offer for every LGPL part.
///
/// # Errors
///
/// Refuses a library license outside [`ACCEPTED_LICENSES`] and
/// [`CUSTOM_LICENSED`], and an LGPL part whose owner's locked source is not
/// released.
fn notice(
    release: &Release,
    summary: &Value,
    lock: &Value,
    licenses: &[(String, Vec<u8>)],
    sources: &[(String, Vec<u8>)],
) -> DynResult<String> {
    let artifacts = summary["artifacts"]
        .as_object()
        .ok_or_else(|| io::Error::other("SUMMARY.json has no artifacts object"))?;
    for (name, entry) in artifacts {
        let license = entry["license"].as_str().unwrap_or_default();
        if !is_accepted_license(name, license) {
            return Err(
                io::Error::other(format!("{name} has the unaccepted license {license}")).into(),
            );
        }
    }
    let freetype_licensed = artifacts.values().any(|entry| entry["license"] == "FTL");
    if freetype_licensed && !licenses.iter().any(|(file, _)| file.ends_with("+FTL.TXT")) {
        return Err(io::Error::other(
            "a library is under the FreeType License, but no FTL.TXT is exported with it",
        )
        .into());
    }
    let mut lgpl_parts = Vec::new();
    for (file, bytes) in licenses {
        if let Some((owner, path)) = file.split_once('+')
            && is_lgpl(bytes)
        {
            lgpl_parts.push(format!(
                "{owner} {} (THIRD-PARTY/php/{file}): {}",
                path.rsplit_once('+')
                    .map_or(path, |(directory, _)| directory)
                    .replace('+', "/"),
                released_source(lock, owner, sources)?,
            ));
        }
    }

    let licensing = &release.licensing;
    let mut text = format!(
        "Ripht's crates are licensed {crates}.\n\
         {texts} hold those licenses' terms.\n\
         \n\
         Ripht {version}'s source is {archive}, released with this\n\
         {kind}, and {REPOSITORY} at commit {commit}.\n",
        crates = crate_licenses(&licensing.crates),
        texts = licensing
            .texts
            .iter()
            .map(|(name, _)| name.as_str())
            .chain(["THIRD-PARTY/composer.txt"])
            .collect::<Vec<_>>()
            .join(", "),
        version = release.version,
        archive = release.source_archive(),
        kind = release.archive_kind(),
        commit = release.commit,
    );
    for portion in &licensing.portions {
        text.push_str(&format!(
            "\nThe {} portions, under {}, are in:\n\n",
            portion.license, portion.text
        ));
        for file in &portion.files {
            text.push_str(&format!("  {file}\n"));
        }
    }
    text.push_str(
        "\nThe composer.phar in ripht-composer holds Composer and other software, under the\n\
         licenses in THIRD-PARTY/composer.txt.\n",
    );
    text.push_str(&format!(
        "\n{binary} statically links PHP {php} and the libraries static-php-cli built\n\
         with it, under the licenses in THIRD-PARTY/php: SUMMARY.json lists each\n\
         library, a <library>+<path> file is the license of code that library\n\
         bundles at <path>, and BUILD-LOCK.json names every exact source. The Rust\n\
         crates and standard library it links are listed with their licenses in\n\
         THIRD-PARTY/rust.txt.",
        binary = release.binary(),
        php = release.php_version,
    ));
    if release.is_windows() {
        text.push_str(&format!(
            " runtime/worker.exe is a copy of bin/ripht.exe.\n\
             runtime/prefix/ and {prefix}.zip carry its static PHP build\n\
             prefix from the same PHP build under the same third-party licenses.\n",
            prefix = release.prefix_name(),
        ));
    } else {
        text.push_str(
            " runtime/worker is a copy of bin/ripht. runtime/php\n\
             and runtime/prefix/ carry PHP and its static build prefix from the same\n\
             PHP build under the same third-party licenses.\n",
        );
    }
    let statements = required_statements(summary);
    if !statements.is_empty() {
        text.push_str("\nThose licenses require these statements:\n");
        for statement in statements {
            text.push_str(&format!("\n  \"{statement}\"\n"));
        }
    }
    let acknowledgments = acknowledgments(licenses);
    if !acknowledgments.is_empty() {
        text.push_str("\nThose licenses ask for these acknowledgments:\n");
        for acknowledgment in acknowledgments {
            text.push_str(&format!("\n  \"{acknowledgment}\"\n"));
        }
    }
    if !lgpl_parts.is_empty() {
        text.push_str(&format!(
            "\nThese parts of {binary} are under the GNU Lesser General Public License;\n\
             each one's exact source is released with this {kind}:\n\n",
            binary = release.binary(),
            kind = release.archive_kind(),
        ));
        for part in &lgpl_parts {
            text.push_str(&format!("  {part}\n"));
        }
        let recipe = if release.is_windows() {
            format!(
                "the prefix job of .github/workflows/windows-php-prefix.yml (PHP {})",
                release.branch()
            )
        } else {
            format!(
                ".github/php-prefix/recipe.{}-{}.json",
                release.platform,
                release.branch()
            )
        };
        text.push_str(&format!(
            "\nTo relink {binary} against a modified copy, build the PHP prefix from\n\
             {recipe} in {archive} with the\n\
             modified source, then run `cargo build --release -p ripht-cli` with\n\
             RIPHT_PHP_SAPI_PREFIX naming that prefix.\n",
            binary = release.binary(),
            archive = release.source_archive(),
        ));
    }
    Ok(text)
}

/// The released source whose SHA-256 the build lock records for `name`.
fn released_source<'a>(
    lock: &Value,
    name: &str,
    sources: &'a [(String, Vec<u8>)],
) -> DynResult<&'a str> {
    let digest = lock["artifacts"]
        .as_array()
        .and_then(|locked| locked.iter().find(|entry| entry["name"] == name))
        .and_then(|entry| entry["sha256"].as_str())
        .ok_or_else(|| io::Error::other(format!("the build lock records no sha256 for {name}")))?;
    sources
        .iter()
        .find(|(_, bytes)| format!("{:x}", Sha256::digest(bytes)) == digest)
        .map(|(source, _)| source.as_str())
        .ok_or_else(|| {
            io::Error::other(format!(
                "{name} has LGPL parts, but no released source has its locked sha256 {digest}"
            ))
            .into()
        })
}

/// `MIT` for the crates under it alone, then each other license expression
/// with the crates under it.
fn crate_licenses(crates: &[(String, String)]) -> String {
    let mut by_license = std::collections::BTreeMap::<&str, Vec<&str>>::new();
    for (name, license) in crates {
        by_license.entry(license).or_default().push(name);
    }
    let mut groups = Vec::new();
    if by_license.remove("MIT").is_some() {
        groups.push("MIT".to_string());
    }
    groups.extend(
        by_license
            .into_iter()
            .map(|(license, names)| format!("{}: {license}", names.join(", "))),
    );
    groups.join("; ")
}

/// The statements [`REQUIRED_STATEMENTS`] holds for the licenses `summary`'s
/// libraries carry, each once.
pub(crate) fn required_statements(summary: &Value) -> Vec<&'static str> {
    REQUIRED_STATEMENTS
        .iter()
        .filter(|(license, _)| {
            summary["artifacts"].as_object().is_some_and(|artifacts| {
                artifacts.values().any(|entry| entry["license"] == *license)
            })
        })
        .map(|(_, statement)| *statement)
        .collect()
}

/// Whether a license text is the GNU Lesser, or Library, General Public
/// License.
pub(crate) fn is_lgpl(text: &[u8]) -> bool {
    let text = String::from_utf8_lossy(text).to_ascii_uppercase();
    text.contains("GNU LESSER GENERAL PUBLIC LICENSE")
        || text.contains("GNU LIBRARY GENERAL PUBLIC LICENSE")
}

/// Whether `library`'s `license` is one a release may link.
fn is_accepted_license(library: &str, license: &str) -> bool {
    ACCEPTED_LICENSES.contains(&license)
        || license == "Custom" && CUSTOM_LICENSED.contains(&library)
}

/// Every quoted "This product includes ..." clause in `licenses`, in file
/// order, each once and with its whitespace collapsed.
pub(crate) fn acknowledgments(licenses: &[(String, Vec<u8>)]) -> Vec<String> {
    let mut found = Vec::<String>::new();
    for (_, bytes) in licenses {
        let text = String::from_utf8_lossy(bytes);
        let mut rest = text.as_ref();
        while let Some(start) = rest.find("\"This product includes") {
            let quoted = &rest[start + 1..];
            let Some(end) = quoted.find('"') else {
                break;
            };
            let clause = quoted[..end]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !found.contains(&clause) {
                found.push(clause);
            }
            rest = &quoted[end + 1..];
        }
    }
    found
}

/// A gzip-compressed tar of `entries`, owned by root and dated `timestamp`,
/// so the same inputs give the same bytes.
#[cfg(unix)]
fn tarball(entries: &[Entry], timestamp: u64) -> io::Result<Vec<u8>> {
    let encoder = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::best());
    let mut builder = tar::Builder::new(encoder);
    builder.mode(tar::HeaderMode::Deterministic);
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(timestamp);
        header.set_uid(0);
        header.set_gid(0);
        match entry {
            Entry::Directory(path) => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                header.set_size(0);
                builder.append_data(&mut header, path, io::empty())?;
            }
            Entry::File { path, bytes, mode } => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(*mode);
                header.set_size(bytes.len() as u64);
                builder.append_data(&mut header, path, bytes.as_slice())?;
            }
            Entry::DiskFile { path, source, mode } => {
                let file = fs::File::open(source)?;

                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(*mode);
                header.set_size(file.metadata()?.len());
                builder.append_data(&mut header, path, file)?;
            }
            Entry::Symlink { path, target } => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                builder.append_link(&mut header, path, target)?;
            }
        }
    }
    builder.into_inner()?.finish()
}

fn php_version(prefix: &Path) -> DynResult<String> {
    let header = fs::read_to_string(prefix.join("include/php/main/php_version.h"))?;
    header
        .lines()
        .find_map(|line| line.strip_prefix("#define PHP_VERSION \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .ok_or_else(|| io::Error::other("php_version.h defines no PHP_VERSION").into())
}

/// The release platform of a prefix, from its link plan's target.
fn platform(prefix: &Path) -> DynResult<&'static str> {
    let plan: Value = serde_json::from_slice(&fs::read(prefix.join("lib/ripht-link-plan.json"))?)?;
    let target = &plan["target"];
    match (
        target["os"].as_str(),
        target["arch"].as_str(),
        target["env"].as_str(),
    ) {
        (Some("macos"), Some("aarch64"), _) => Ok("macos-arm64"),
        (Some("macos"), Some("x86_64"), _) => Ok("macos-x86_64"),
        (Some("linux"), Some("x86_64"), Some("gnu")) => Ok("linux-glibc-x86_64"),
        (Some("linux"), Some("aarch64"), Some("gnu")) => Ok("linux-glibc-arm64"),
        (Some("windows"), Some("x86_64"), Some("msvc")) => Ok("windows-x86_64"),
        _ => Err(io::Error::other(format!(
            "no release platform for the link-plan target {target}"
        ))
        .into()),
    }
}

fn cli_version(metadata: &cargo_metadata::Metadata) -> DynResult<String> {
    metadata
        .packages
        .iter()
        .find(|package| package.name.as_str() == "ripht-cli")
        .map(|package| package.version.to_string())
        .ok_or_else(|| io::Error::other("the workspace has no ripht-cli package").into())
}

/// Ripht's licenses at `commit`: each crate's expression, the license texts,
/// and for each license beside MIT the files whose header names it.
fn licensing(
    workspace: &Path,
    commit: &str,
    metadata: &cargo_metadata::Metadata,
) -> DynResult<Licensing> {
    let mut crates = Vec::new();
    let mut directories = Vec::new();
    for package in metadata.workspace_packages() {
        let Some(license) = &package.license else {
            continue;
        };
        let directory = package
            .manifest_path
            .parent()
            .and_then(|directory| directory.strip_prefix(workspace).ok())
            .ok_or_else(|| {
                io::Error::other(format!("{} is outside the workspace", package.name))
            })?;
        crates.push((package.name.to_string(), license.clone()));
        directories.push((license.clone(), directory.to_string()));
    }
    crates.sort();

    let mut portions = Vec::new();
    for (license, phrase, text) in PORTION_LICENSES {
        let under = directories
            .iter()
            .filter(|(expression, _)| carries(expression, license))
            .map(|(_, directory)| directory.clone())
            .collect::<Vec<_>>();
        portions.push(Portion {
            license,
            text,
            files: portion_files(workspace, commit, &under, phrase)?,
        });
    }
    Ok(Licensing {
        crates,
        texts: vec![
            (
                "LICENSE".to_string(),
                git_blob(workspace, commit, "LICENSE")?,
            ),
            (
                "LICENSE-PHP".to_string(),
                git_blob(workspace, commit, PHP_LICENSE_TEXT)?,
            ),
            (
                "LICENSE-PostgreSQL".to_string(),
                header_comment(&git_blob(workspace, commit, POSTGRESQL_NOTICE)?)?.into_bytes(),
            ),
        ],
        portions,
        composer: git_blob(workspace, commit, COMPOSER_LICENSES)?,
    })
}

/// Whether an SPDX `expression` of licenses joined by `AND` carries `license`.
fn carries(expression: &str, license: &str) -> bool {
    expression.split(" AND ").any(|id| id == license)
}

/// The files under `src/` or `csrc/` in `directories` at `commit` whose text
/// names `phrase`, ignoring case, other than license texts.
fn portion_files(
    workspace: &Path,
    commit: &str,
    directories: &[String],
    phrase: &str,
) -> io::Result<Vec<String>> {
    if directories.is_empty() {
        return Ok(Vec::new());
    }
    let output = Command::new("git")
        .current_dir(workspace)
        .args(["grep", "-l", "-i", "-F", "-e", phrase, commit, "--"])
        .args(directories)
        .output()?;
    // git grep exits 1 when nothing matches.
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(io::Error::other(format!(
            "git grep {phrase} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix(commit)?.strip_prefix(':'))
        .filter(|path| {
            let compiled = path.contains("/src/") || path.contains("/csrc/");
            compiled
                && !path
                    .rsplit('/')
                    .next()
                    .unwrap_or(path)
                    .starts_with("LICENSE")
        })
        .map(str::to_string)
        .collect())
}

/// The license in a C source's leading `/* ... */` comment, without its
/// markers: its paragraphs through the last one in capitals, the warranty
/// disclaimer that closes a license.
fn header_comment(source: &[u8]) -> DynResult<String> {
    let source = String::from_utf8_lossy(source);
    let body = source
        .trim_start()
        .strip_prefix("/*")
        .and_then(|rest| rest.split_once("*/"))
        .map(|(body, _)| body)
        .ok_or_else(|| io::Error::other("the source opens with no comment"))?;
    let mut text = String::new();
    for line in body.lines().skip_while(|line| line.trim().is_empty()) {
        let line = line.trim_start();
        let line = line.strip_prefix('*').unwrap_or(line);
        text.push_str(line.strip_prefix(' ').unwrap_or(line).trim_end());
        text.push('\n');
    }
    let paragraphs = text.trim_end().split("\n\n").collect::<Vec<_>>();
    let disclaimer = paragraphs
        .iter()
        .rposition(|paragraph| {
            paragraph.contains(|character: char| character.is_ascii_uppercase())
                && !paragraph.contains(|character: char| character.is_ascii_lowercase())
        })
        .ok_or_else(|| io::Error::other("the comment holds no disclaimer in capitals"))?;
    Ok(paragraphs[..=disclaimer].join("\n\n") + "\n")
}

fn require_empty(output: &Path) -> io::Result<()> {
    if !output.is_dir() {
        fs::create_dir_all(output)?;
    }
    if fs::read_dir(output)?.next().transpose()?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("package-release output is not empty: {}", output.display()),
        ));
    }
    Ok(())
}

fn require_clean_tree(workspace: &Path) -> io::Result<()> {
    if git_output(
        workspace,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    )?
    .is_empty()
    {
        return Ok(());
    }
    Err(io::Error::other(
        "package-release requires a clean tree so the tarball names one exact source commit",
    ))
}

fn git_output(workspace: &Path, args: &[&str]) -> io::Result<String> {
    let output = Command::new("git")
        .current_dir(workspace)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_blob(workspace: &Path, commit: &str, path: &str) -> io::Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(workspace)
        .args(["show", &format!("{commit}:{path}")])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!("git show {commit}:{path} failed")));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn licensing() -> Licensing {
        Licensing {
            crates: [
                ("ripht", "MIT AND PHP-3.01"),
                ("ripht-cli", "MIT"),
                ("ripht-host", "MIT AND PHP-3.01"),
                ("ripht-php-sapi", "MIT AND PostgreSQL AND PHP-3.01"),
            ]
            .map(|(name, license)| (name.to_string(), license.to_string()))
            .to_vec(),
            texts: [
                ("LICENSE", "MIT terms"),
                ("LICENSE-PHP", "PHP terms"),
                ("LICENSE-PostgreSQL", "PostgreSQL terms"),
            ]
            .map(|(name, text)| (name.to_string(), text.as_bytes().to_vec()))
            .to_vec(),
            portions: vec![
                Portion {
                    license: "PHP-3.01",
                    text: "LICENSE-PHP",
                    files: vec![
                        "crates/ripht/src/command.rs".to_string(),
                        "crates/ripht-host/src/http.rs".to_string(),
                    ],
                },
                Portion {
                    license: "PostgreSQL",
                    text: "LICENSE-PostgreSQL",
                    files: vec!["crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c".to_string()],
                },
            ],
            composer: b"Composer terms".to_vec(),
        }
    }

    fn release() -> Release {
        Release {
            version: "0.3.0-beta.1".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            php_version: "8.5.12".to_string(),
            platform: "linux-glibc-x86_64",
            licensing: licensing(),
        }
    }

    const PHP_SOURCE: &str = "php source";
    #[cfg(unix)]
    const TIMESTAMP: u64 = 1_700_000_000;

    fn artifact(is_lgpl: bool) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("licenses")).unwrap();
        fs::create_dir(root.path().join("sources")).unwrap();
        let artifacts = serde_json::json!({
            "zlib": {"license": "Zlib-Custom"},
            "php-src": {"license": "PHP-3.01"},
        });
        fs::write(root.path().join("licenses/zlib_LICENSE.txt"), "zlib terms").unwrap();
        fs::write(
            root.path().join("licenses/php-src_LICENSE.txt"),
            "4. ... the following\n     acknowledgment:\n     \"This product includes PHP software, freely available from\n     <http://www.php.net/software/>\".\n",
        )
        .unwrap();
        fs::write(root.path().join("sources/php-8.5.12.tar.xz"), PHP_SOURCE).unwrap();
        if is_lgpl {
            fs::write(
                root.path()
                    .join("licenses/php-src+ext+mbstring+libmbfl+LICENSE"),
                "GNU LESSER GENERAL PUBLIC LICENSE Version 2.1",
            )
            .unwrap();
            fs::write(
                root.path()
                    .join("licenses/php-src+ext+bcmath+libbcmath+LICENSE"),
                "GNU LIBRARY GENERAL PUBLIC LICENSE Version 2",
            )
            .unwrap();
        }
        write_summary(root.path(), artifacts);
        fs::write(
            root.path().join("stage.json"),
            serde_json::to_vec(&serde_json::json!({"build_lock": {"artifacts": [
                {"name": "php-src", "location": "https://www.php.net/distributions/", "sha256": format!("{:x}", Sha256::digest(PHP_SOURCE))},
                {"name": "zlib", "location": "https://zlib.net/", "sha256": "38ef"},
            ]}}))
            .unwrap(),
        )
        .unwrap();
        root
    }

    fn write_summary(artifact: &Path, artifacts: Value) {
        fs::write(
            artifact.join("licenses/SUMMARY.json"),
            serde_json::to_vec(&serde_json::json!({ "artifacts": artifacts })).unwrap(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn listing(bytes: &[u8]) -> Vec<(String, tar::EntryType, u32, Option<String>)> {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let header = entry.header();
                (
                    entry.path().unwrap().display().to_string(),
                    header.entry_type(),
                    header.mode().unwrap(),
                    entry
                        .link_name()
                        .unwrap()
                        .map(|target| target.display().to_string()),
                )
            })
            .collect()
    }

    #[cfg(unix)]
    fn artifact_entries(artifact: &Path) -> Vec<Entry> {
        entries(
            &release(),
            b"binary",
            b"crates",
            artifact,
            &regular_files(&artifact.join("sources")).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn php_sources_have_distinct_asset_names_across_versions() {
        let sources = tempfile::tempdir().unwrap();
        fs::write(sources.path().join("php-src.tar.gz"), b"php source").unwrap();

        for version in ["8.4.29", "8.5.14", "8.6.1"] {
            let assets = source_assets(sources.path(), version).unwrap();
            assert_eq!(
                assets,
                vec![(format!("php-{version}.tar.gz"), b"php source".to_vec())]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_tarball_holds_the_binary_the_php_name_and_the_notices() {
        let artifact = artifact(false);
        let bytes = tarball(&artifact_entries(artifact.path()), TIMESTAMP).unwrap();
        let root = "ripht-0.3.0-beta.1-php8.5.12-linux-glibc-x86_64";
        let paths = listing(&bytes)
            .into_iter()
            .map(|(path, kind, mode, target)| (path.replace(root, "R"), kind, mode, target))
            .collect::<Vec<_>>();
        let directory = |path: &str| (format!("{path}/"), tar::EntryType::Directory, 0o755, None);
        let file = |path: &str, mode| (path.to_string(), tar::EntryType::Regular, mode, None);
        assert_eq!(
            paths,
            [
                directory("R"),
                file("R/LICENSE", 0o644),
                file("R/LICENSE-PHP", 0o644),
                file("R/LICENSE-PostgreSQL", 0o644),
                file("R/NOTICE", 0o644),
                directory("R/THIRD-PARTY"),
                directory("R/THIRD-PARTY/php"),
                file("R/THIRD-PARTY/php/BUILD-LOCK.json", 0o644),
                file("R/THIRD-PARTY/php/SUMMARY.json", 0o644),
                file("R/THIRD-PARTY/php/php-src_LICENSE.txt", 0o644),
                file("R/THIRD-PARTY/php/zlib_LICENSE.txt", 0o644),
                file("R/THIRD-PARTY/composer.txt", 0o644),
                file("R/THIRD-PARTY/rust.txt", 0o644),
                directory("R/bin"),
                (
                    "R/bin/php".to_string(),
                    tar::EntryType::Symlink,
                    0o777,
                    Some("ripht".to_string())
                ),
                file("R/bin/ripht", 0o755),
                directory("R/lib"),
                directory("R/lib/php"),
                directory("R/lib/php/extensions"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_tarball_holds_composer_s_licenses_unchanged() {
        let licenses = fs::read(workspace_root().unwrap().join(COMPOSER_LICENSES)).unwrap();
        let mut release = release();
        release.licensing.composer = licenses.clone();
        let artifact = artifact(false);
        let entries = entries(&release, b"binary", b"crates", artifact.path(), &[]).unwrap();
        let bytes = tarball(&entries, TIMESTAMP).unwrap();

        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let mut packaged = archive
            .entries()
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.path().unwrap().ends_with("THIRD-PARTY/composer.txt"))
            .unwrap();
        let mut text = Vec::new();
        io::Read::read_to_end(&mut packaged, &mut text).unwrap();
        assert!(text == licenses);
    }

    #[cfg(unix)]
    #[test]
    fn a_frozen_generation_retains_its_executable_files_in_the_tarball() {
        use std::os::unix::fs::PermissionsExt;

        let generation = tempfile::tempdir().unwrap();
        let worker = generation.path().join("worker");
        fs::write(&worker, "worker").unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(generation.path(), fs::Permissions::from_mode(0o555)).unwrap();

        let mut entries = Vec::new();
        let added = append_generation(&mut entries, generation.path(), "R/runtime");
        fs::set_permissions(generation.path(), fs::Permissions::from_mode(0o755)).unwrap();
        added.unwrap();

        let bytes = tarball(&entries, TIMESTAMP).unwrap();
        assert_eq!(
            listing(&bytes),
            [
                (
                    "R/runtime/".to_string(),
                    tar::EntryType::Directory,
                    0o755,
                    None
                ),
                (
                    "R/runtime/worker".to_string(),
                    tar::EntryType::Regular,
                    0o755,
                    None
                ),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_generation_cannot_archive_a_symlink_even_with_a_relative_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let generation = tempfile::tempdir().unwrap();
        symlink("worker", generation.path().join("php")).unwrap();
        fs::set_permissions(generation.path(), fs::Permissions::from_mode(0o555)).unwrap();

        let error = append_generation(&mut Vec::new(), generation.path(), "R/runtime")
            .unwrap_err()
            .to_string();
        fs::set_permissions(generation.path(), fs::Permissions::from_mode(0o755)).unwrap();

        assert!(error.contains("php"), "{error}");
        assert!(error.contains("frozen generation"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn the_same_inputs_give_the_same_bytes() {
        let artifact = artifact(true);
        let first = tarball(&artifact_entries(artifact.path()), TIMESTAMP).unwrap();
        let second = tarball(&artifact_entries(artifact.path()), TIMESTAMP).unwrap();
        assert_eq!(first, second);
    }

    fn artifact_notice(artifact: &Path) -> DynResult<String> {
        let summary: Value =
            serde_json::from_slice(&fs::read(artifact.join("licenses/SUMMARY.json")).unwrap())
                .unwrap();
        let stage: Value =
            serde_json::from_slice(&fs::read(artifact.join("stage.json")).unwrap()).unwrap();
        notice(
            &release(),
            &summary,
            &stage["build_lock"],
            &regular_files(&artifact.join("licenses")).unwrap(),
            &regular_files(&artifact.join("sources")).unwrap(),
        )
    }

    #[test]
    fn the_notice_names_ripht_s_licenses_and_the_files_under_each() {
        let artifact = artifact(false);
        let text = artifact_notice(artifact.path()).unwrap();
        assert!(text.contains(
            "Ripht's crates are licensed MIT; ripht, ripht-host: MIT AND PHP-3.01; ripht-php-sapi: MIT AND PostgreSQL AND PHP-3.01.\n"
        ), "{text}");
        assert!(text.contains(
            "\nThe PHP-3.01 portions, under LICENSE-PHP, are in:\n\n  crates/ripht/src/command.rs\n  crates/ripht-host/src/http.rs\n"
        ), "{text}");
        assert!(text.contains(
            "\nThe PostgreSQL portions, under LICENSE-PostgreSQL, are in:\n\n  crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c\n"
        ), "{text}");
        assert!(text.contains(
            "\nThe composer.phar in ripht-composer holds Composer and other software, under the\nlicenses in THIRD-PARTY/composer.txt.\n"
        ), "{text}");
        assert!(text.contains(
            "\nLICENSE, LICENSE-PHP, LICENSE-PostgreSQL, THIRD-PARTY/composer.txt hold those licenses' terms.\n\nRipht 0.3.0-beta.1's source is ripht-0.3.0-beta.1-source.tar.gz, released with this\ntarball, and https://github.com/riphtstack/ripht at commit 0123456789abcdef0123456789abcdef01234567.\n"
        ), "{text}");
        assert!(
            text.contains("bin/ripht statically links PHP 8.5.12 "),
            "{text}"
        );
    }

    #[test]
    fn a_windows_notice_names_ripht_exe_the_prefix_zip_and_the_prefix_job() {
        let artifact = artifact(true);
        let summary: Value = serde_json::from_slice(
            &fs::read(artifact.path().join("licenses/SUMMARY.json")).unwrap(),
        )
        .unwrap();
        let stage: Value =
            serde_json::from_slice(&fs::read(artifact.path().join("stage.json")).unwrap()).unwrap();
        let release = Release {
            platform: "windows-x86_64",
            ..release()
        };
        let text = notice(
            &release,
            &summary,
            &stage["build_lock"],
            &regular_files(&artifact.path().join("licenses")).unwrap(),
            &regular_files(&artifact.path().join("sources")).unwrap(),
        )
        .unwrap();
        for expected in [
            "source.tar.gz, released with this\nzip, and",
            "\nbin/ripht.exe statically links PHP 8.5.12 ",
            "These parts of bin/ripht.exe are under the GNU Lesser General Public License;\neach one's exact source is released with this zip:",
            "To relink bin/ripht.exe against a modified copy, build the PHP prefix from\nthe prefix job of .github/workflows/windows-php-prefix.yml (PHP 8.5) in ripht-0.3.0-beta.1-source.tar.gz",
            "THIRD-PARTY/rust.txt. runtime/worker.exe is a copy of bin/ripht.exe.\nruntime/prefix/ and ripht-prefix-0.3.0-beta.1-php8.5.12-windows-x86_64.zip carry its static PHP build\nprefix",
        ] {
            assert!(text.contains(expected), "{expected:?} in {text}");
        }
    }

    #[test]
    fn a_windows_zip_holds_the_runtime_built_for_its_ripht_exe() {
        let tree = tempfile::tempdir().unwrap();
        fs::create_dir_all(tree.path().join("prefix/lib")).unwrap();
        fs::write(tree.path().join("prefix/lib/php8embed.lib"), b"archive").unwrap();
        fs::write(tree.path().join("ripht-runtime.json"), b"{}").unwrap();
        fs::write(tree.path().join("worker.exe"), b"ripht.exe").unwrap();
        let mut entries = Vec::new();

        append_runtime(&mut entries, tree.path(), "R", b"ripht.exe").unwrap();

        let mut archive = zip::ZipArchive::new(io::Cursor::new(zip(&entries).unwrap())).unwrap();
        let names = (0..archive.len())
            .map(|index| {
                archive
                    .by_index(index)
                    .unwrap()
                    .name()
                    .unwrap()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "R/runtime/",
                "R/runtime/prefix/",
                "R/runtime/prefix/lib/",
                "R/runtime/prefix/lib/php8embed.lib",
                "R/runtime/ripht-runtime.json",
                "R/runtime/worker.exe",
            ]
        );
        let error = append_runtime(&mut Vec::new(), tree.path(), "R", b"another ripht.exe")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a copy of"), "{error}");
    }

    #[test]
    fn a_zip_holds_its_entries_and_the_same_inputs_give_the_same_bytes() {
        let disk = tempfile::tempdir().unwrap();
        fs::create_dir(disk.path().join("lib")).unwrap();
        fs::write(disk.path().join("lib/php8embed.lib"), b"archive").unwrap();
        let mut entries = vec![
            Entry::Directory("R/".to_string()),
            Entry::File {
                path: "R/NOTICE".to_string(),
                bytes: b"notice".to_vec(),
                mode: 0o644,
            },
        ];
        append_tree(&mut entries, &disk.path().join("lib"), "R/lib").unwrap();
        let bytes = zip(&entries).unwrap();
        assert_eq!(bytes, zip(&entries).unwrap());

        let mut archive = zip::ZipArchive::new(io::Cursor::new(bytes)).unwrap();
        let names = (0..archive.len())
            .map(|index| {
                archive
                    .by_index(index)
                    .unwrap()
                    .name()
                    .unwrap()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["R/", "R/NOTICE", "R/lib/", "R/lib/php8embed.lib"]);
        let mut library = String::new();
        io::Read::read_to_string(
            &mut archive.by_name("R/lib/php8embed.lib").unwrap(),
            &mut library,
        )
        .unwrap();
        assert_eq!(library, "archive");

        #[cfg(unix)]
        {
            let symlink = [Entry::Symlink {
                path: "R/bin/php".to_string(),
                target: "ripht".to_string(),
            }];
            assert!(zip(&symlink).is_err());
        }
    }

    #[test]
    fn crate_licenses_name_mit_once_and_every_other_license_by_crate() {
        assert_eq!(
            crate_licenses(&licensing().crates),
            "MIT; ripht, ripht-host: MIT AND PHP-3.01; ripht-php-sapi: MIT AND PostgreSQL AND PHP-3.01"
        );
        assert_eq!(
            crate_licenses(&[("ripht-cli".to_string(), "MIT".to_string())]),
            "MIT"
        );
    }

    #[test]
    fn every_lgpl_part_names_its_source_found_by_the_locked_digest() {
        let artifact = artifact(true);
        let text = artifact_notice(artifact.path()).unwrap();
        assert!(text.contains(
            "  php-src ext/bcmath/libbcmath (THIRD-PARTY/php/php-src+ext+bcmath+libbcmath+LICENSE): php-8.5.12.tar.xz\n  php-src ext/mbstring/libmbfl (THIRD-PARTY/php/php-src+ext+mbstring+libmbfl+LICENSE): php-8.5.12.tar.xz\n"
        ), "{text}");
        assert!(text.contains(".github/php-prefix/recipe.linux-glibc-x86_64-8.5.json in ripht-0.3.0-beta.1-source.tar.gz"));

        fs::write(
            artifact.path().join("sources/php-8.5.12.tar.xz"),
            "other source",
        )
        .unwrap();
        let error = artifact_notice(artifact.path()).unwrap_err().to_string();
        assert!(error.contains("php-src"), "{error}");
        fs::remove_file(artifact.path().join("sources/php-8.5.12.tar.xz")).unwrap();
        assert!(artifact_notice(artifact.path()).is_err());

        let permissive = self::artifact(false);
        let text = artifact_notice(permissive.path()).unwrap();
        assert!(!text.contains("Lesser General Public License"));
    }

    #[test]
    fn an_lgpl_library_is_refused() {
        let artifact = artifact(true);
        write_summary(
            artifact.path(),
            serde_json::json!({"libiconv": {"license": "LGPL-2.0-or-later"}}),
        );
        let error = artifact_notice(artifact.path()).unwrap_err().to_string();
        assert!(error.contains("libiconv"), "{error}");
        assert!(error.contains("LGPL-2.0-or-later"), "{error}");
    }

    #[test]
    fn a_license_s_required_statement_is_stated_once() {
        let artifact = artifact(false);
        write_summary(
            artifact.path(),
            serde_json::json!({
                "freetype": {"license": "FTL"},
                "libjpeg": {"license": "IJG"},
                "other-jpeg": {"license": "IJG"},
            }),
        );
        let error = artifact_notice(artifact.path()).unwrap_err().to_string();
        assert!(error.contains("FTL.TXT"), "{error}");
        fs::write(
            artifact.path().join("licenses/freetype+docs+FTL.TXT"),
            "The FreeType Project LICENSE",
        )
        .unwrap();
        let text = artifact_notice(artifact.path()).unwrap();
        for (_, statement) in REQUIRED_STATEMENTS {
            assert_eq!(
                text.matches(&format!("\n  \"{statement}\"\n")).count(),
                1,
                "{text}"
            );
        }

        let summary = serde_json::json!({"artifacts": {"libjpeg": {"license": "IJG"}}});
        assert_eq!(
            required_statements(&summary),
            ["This software is based in part on the work of the Independent JPEG Group."]
        );
        assert!(required_statements(&serde_json::json!({"artifacts": {}})).is_empty());
    }

    #[test]
    fn a_license_s_acknowledgment_is_quoted_once() {
        let artifact = artifact(false);
        fs::write(
            artifact.path().join("licenses/php-src+Zend+LICENSE"),
            "\"This product includes PHP software, freely available from <http://www.php.net/software/>\"",
        )
        .unwrap();
        let text = artifact_notice(artifact.path()).unwrap();
        assert_eq!(
            text.matches("\n  \"This product includes PHP software, freely available from <http://www.php.net/software/>\"\n")
                .count(),
            1
        );
    }

    #[test]
    fn an_unaccepted_library_license_is_refused() {
        let artifact = artifact(false);
        for (name, license) in [("readline", "GPL-3.0-or-later"), ("mystery", "Custom")] {
            write_summary(
                artifact.path(),
                serde_json::json!({name: {"license": license}}),
            );
            let error = artifact_notice(artifact.path()).unwrap_err().to_string();
            assert!(error.contains(name), "{error}");
        }
        write_summary(
            artifact.path(),
            serde_json::json!({"onig": {"license": "Custom"}}),
        );
        assert!(artifact_notice(artifact.path()).is_ok());
    }

    #[test]
    fn a_platform_comes_from_the_link_plan_target() {
        let prefix = tempfile::tempdir().unwrap();
        fs::create_dir(prefix.path().join("lib")).unwrap();
        for (target, expected) in [
            (
                serde_json::json!({"os": "macos", "arch": "aarch64", "env": ""}),
                Some("macos-arm64"),
            ),
            (
                serde_json::json!({"os": "macos", "arch": "x86_64", "env": ""}),
                Some("macos-x86_64"),
            ),
            (
                serde_json::json!({"os": "linux", "arch": "x86_64", "env": "gnu"}),
                Some("linux-glibc-x86_64"),
            ),
            (
                serde_json::json!({"os": "linux", "arch": "aarch64", "env": "gnu"}),
                Some("linux-glibc-arm64"),
            ),
            (
                serde_json::json!({"os": "windows", "arch": "x86_64", "env": "msvc"}),
                Some("windows-x86_64"),
            ),
            (
                serde_json::json!({"os": "linux", "arch": "x86_64", "env": "musl"}),
                None,
            ),
        ] {
            fs::write(
                prefix.path().join("lib/ripht-link-plan.json"),
                serde_json::to_vec(&serde_json::json!({ "target": target })).unwrap(),
            )
            .unwrap();
            assert_eq!(platform(prefix.path()).ok(), expected);
        }
    }

    #[test]
    fn a_license_export_holds_only_regular_files() {
        let artifact = artifact(false);
        fs::create_dir(artifact.path().join("licenses/nested")).unwrap();
        assert!(regular_files(&artifact.path().join("licenses")).is_err());
    }

    #[test]
    fn the_output_is_created_or_must_be_empty() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("dist");
        require_empty(&output).unwrap();
        assert!(output.is_dir());
        require_empty(&output).unwrap();
        fs::write(output.join("SHA256SUMS"), "").unwrap();
        assert!(require_empty(&output).is_err());
    }

    /// A repository holding one commit of `LICENSE` and two sources, one
    /// naming the PHP License in its header.
    fn repository() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("LICENSE"), "MIT terms").unwrap();
        fs::create_dir_all(root.path().join("crate/src")).unwrap();
        fs::write(
            root.path().join("crate/src/derived.rs"),
            "//! php-src `main/getopt.c`, PHP License 3.01.\n",
        )
        .unwrap();
        fs::write(root.path().join("crate/src/own.rs"), "//! Ripht's own.\n").unwrap();
        fs::write(root.path().join("crate/LICENSE-PHP"), "The PHP License").unwrap();
        fs::write(
            root.path().join("crate/README.md"),
            "Parts are under the PHP License.",
        )
        .unwrap();
        fs::create_dir_all(root.path().join("crate/csrc/vendor")).unwrap();
        fs::write(
            root.path().join("crate/csrc/vendor/LICENSE.PHP-3.01"),
            "The PHP License",
        )
        .unwrap();
        fs::write(
            root.path().join("crate/csrc/vendor/title.h"),
            "/* subject to version 3.01 of the PHP license */\n",
        )
        .unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "."],
            &[
                "-c",
                "user.name=Ana Ames",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                "License",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(root.path())
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        root
    }

    #[test]
    fn git_reads_the_commit_and_its_files() {
        let repository = repository();
        let commit = git_output(repository.path(), &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(commit.len(), 40);
        assert_eq!(
            git_blob(repository.path(), &commit, "LICENSE").unwrap(),
            b"MIT terms"
        );
        assert!(git_blob(repository.path(), &commit, "absent").is_err());
        assert!(git_output(repository.path(), &["rev-parse", "no-such-ref"]).is_err());
    }

    #[test]
    fn a_portion_s_files_are_the_sources_whose_text_names_its_license() {
        let repository = repository();
        let commit = git_output(repository.path(), &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            portion_files(
                repository.path(),
                &commit,
                &["crate".to_string()],
                "php license"
            )
            .unwrap(),
            ["crate/csrc/vendor/title.h", "crate/src/derived.rs"]
        );
        assert!(
            portion_files(
                repository.path(),
                &commit,
                &["crate".to_string()],
                "PostgreSQL"
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn an_expression_carries_each_license_it_joins() {
        assert!(carries("MIT AND PostgreSQL AND PHP-3.01", "PostgreSQL"));
        assert!(carries("MIT", "MIT"));
        assert!(!carries("MIT", "PHP-3.01"));
        assert!(!carries("MIT AND PHP-3.01", "PHP"));
    }

    #[test]
    fn a_header_comment_loses_its_markers_and_what_follows_its_disclaimer() {
        let source = b"/*\n * PostgreSQL License.\n *\n * Portions Copyright (c) 1994.\n *\n * THE SOFTWARE IS PROVIDED \"AS IS\".\n *\n * The following code is adopted from ps_status.\n */\n\n#include <php.h>\n";
        assert_eq!(
            header_comment(source).unwrap(),
            "PostgreSQL License.\n\nPortions Copyright (c) 1994.\n\nTHE SOFTWARE IS PROVIDED \"AS IS\".\n"
        );
        let unclosed = b"/*\n * PostgreSQL License.\n *\n * Portions Copyright (c) 1994.\n */\n";
        let error = header_comment(unclosed).unwrap_err().to_string();
        assert!(error.contains("no disclaimer"), "{error}");
        assert!(header_comment(b"/*\n * 1994.\n */\n").is_err());
        assert!(header_comment(b"#include <php.h>\n").is_err());
    }

    #[test]
    fn an_lgpl_text_is_named_by_either_title() {
        assert!(is_lgpl(b"GNU Lesser General Public License"));
        assert!(is_lgpl(b"GNU LIBRARY GENERAL PUBLIC LICENSE"));
        assert!(!is_lgpl(b"GNU General Public License"));
    }

    #[test]
    fn the_workspace_s_licensing_matches_its_manifests_and_headers() {
        let workspace = workspace_root().unwrap();
        let metadata = cargo_metadata::MetadataCommand::new()
            .manifest_path(workspace.join("Cargo.toml"))
            .no_deps()
            .exec()
            .unwrap();
        let licensing = super::licensing(&workspace, "HEAD", &metadata).unwrap();
        assert_eq!(
            crate_licenses(&licensing.crates),
            "MIT; ripht-composer: MIT AND BSD-3-Clause AND MPL-2.0; ripht, ripht-host: MIT AND PHP-3.01; ripht-php-sapi: MIT AND PostgreSQL AND PHP-3.01"
        );
        let files = |license| {
            licensing
                .portions
                .iter()
                .find(|portion| portion.license == license)
                .unwrap()
                .files
                .clone()
        };
        assert!(files("PHP-3.01").contains(&"crates/ripht/src/command/getopt.rs".to_string()));
        assert!(files("PHP-3.01").contains(&"crates/ripht-php-sapi/csrc/ripht_cli.c".to_string()));
        assert!(
            files("PostgreSQL")
                .contains(&"crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c".to_string())
        );
        assert!(
            licensing
                .composer
                .starts_with(b"composer.phar holds Composer")
        );
        let postgresql = &licensing.texts[2];
        assert_eq!(postgresql.0, "LICENSE-PostgreSQL");
        let postgresql = String::from_utf8_lossy(&postgresql.1);
        assert!(postgresql.starts_with("PostgreSQL is released under the PostgreSQL License"));
        assert!(
            postgresql.ends_with(
                "PROVIDE MAINTENANCE, SUPPORT, UPDATES, ENHANCEMENTS, OR MODIFICATIONS.\n"
            ),
            "{postgresql}"
        );
    }

    #[test]
    fn a_dirty_tree_is_refused() {
        let repository = repository();
        require_clean_tree(repository.path()).unwrap();
        fs::write(repository.path().join("LICENSE"), "changed").unwrap();
        assert!(require_clean_tree(repository.path()).is_err());
    }

    #[test]
    fn a_branch_is_the_major_and_minor_version() {
        let mut release = release();
        assert_eq!(release.branch(), "8.5");
        release.php_version = "8.6.0RC5".to_string();
        assert_eq!(release.branch(), "8.6");
    }
}
