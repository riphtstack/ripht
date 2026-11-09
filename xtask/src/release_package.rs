//! Deterministic `ripht` release tarballs from a built binary and the PHP
//! prefix artifact it links.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use flate2::{Compression, GzBuilder};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{DynResult, workspace_root};

const REPOSITORY: &str = "https://github.com/riphtstack/ripht";

/// Licenses accepted for the PHP prefix's libraries, as static-php-cli names
/// them. An `LGPL-` license is accepted only with its sources released.
const ACCEPTED_LICENSES: &[&str] = &[
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "FTL",
    "ICU",
    "IJG",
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

#[derive(Debug, Args)]
pub(crate) struct PackageRelease {
    /// The `ripht` executable to package.
    #[arg(long)]
    binary: PathBuf,

    /// An extracted PHP prefix artifact: `php/`, `licenses/`, `sources/` and
    /// `stage.json`.
    #[arg(long)]
    artifact: PathBuf,

    /// The Rust crate notices `cargo about generate` wrote.
    #[arg(long)]
    rust_notices: PathBuf,

    /// New or empty directory that receives the tarball, the released sources
    /// and `SHA256SUMS`.
    #[arg(long)]
    output: PathBuf,
}

/// What a release names: the crate version, the source commit and its time,
/// and the PHP prefix.
struct Release {
    version: String,
    commit: String,
    timestamp: u64,
    php_version: String,
    platform: &'static str,
}

impl Release {
    fn name(&self) -> String {
        format!(
            "ripht-{}-php{}-{}",
            self.version, self.php_version, self.platform
        )
    }

    fn source_archive(&self) -> String {
        format!("ripht-{}-source.tar.gz", self.version)
    }

    fn branch(&self) -> &str {
        let mut parts = self.php_version.splitn(3, '.');
        let major = parts.next().unwrap_or_default();
        let minor = parts.next().unwrap_or_default();
        &self.php_version[..major.len() + 1 + minor.len()]
    }
}

/// One tarball entry, in archive order.
enum Entry {
    Directory(String),
    File {
        path: String,
        bytes: Vec<u8>,
        mode: u32,
    },
    Symlink {
        path: String,
        target: String,
    },
}

pub(crate) fn run(args: PackageRelease) -> DynResult<()> {
    let workspace = workspace_root()?;
    require_clean_tree(&workspace)?;
    let release = Release {
        version: cli_version(&workspace)?,
        commit: git_output(&workspace, &["rev-parse", "HEAD"])?,
        timestamp: git_output(&workspace, &["log", "-1", "--format=%ct"])?.parse()?,
        php_version: php_version(&args.artifact.join("php"))?,
        platform: platform(&args.artifact.join("php"))?,
    };
    require_empty(&args.output)?;

    let sources = regular_files(&args.artifact.join("sources"))?;
    let entries = entries(
        &release,
        &fs::read(&args.binary)?,
        &git_blob(&workspace, &release.commit, "LICENSE")?,
        &fs::read(&args.rust_notices)?,
        &args.artifact,
        &sources,
    )?;
    let mut released = vec![(
        format!("{}.tar.gz", release.name()),
        tarball(&entries, release.timestamp)?,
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

fn entries(
    release: &Release,
    binary: &[u8],
    license: &[u8],
    rust_notices: &[u8],
    artifact: &Path,
    sources: &[(String, Vec<u8>)],
) -> DynResult<Vec<Entry>> {
    let root = release.name();
    let licenses = regular_files(&artifact.join("licenses"))?;
    let summary: Value =
        serde_json::from_slice(&fs::read(artifact.join("licenses/SUMMARY.json"))?)?;
    let stage: Value = serde_json::from_slice(&fs::read(artifact.join("stage.json"))?)?;
    let source_names = sources
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    let notice = notice(release, &summary, &licenses, &source_names)?;

    let mut entries = vec![
        Entry::Directory(format!("{root}/")),
        Entry::File {
            path: format!("{root}/LICENSE"),
            bytes: license.to_vec(),
            mode: 0o644,
        },
        Entry::File {
            path: format!("{root}/NOTICE"),
            bytes: notice.into_bytes(),
            mode: 0o644,
        },
        Entry::Directory(format!("{root}/THIRD-PARTY/")),
        Entry::Directory(format!("{root}/THIRD-PARTY/php/")),
        Entry::File {
            path: format!("{root}/THIRD-PARTY/php/BUILD-LOCK.json"),
            bytes: serde_json::to_vec_pretty(&stage["build_lock"])?,
            mode: 0o644,
        },
    ];
    for (name, bytes) in licenses {
        entries.push(Entry::File {
            path: format!("{root}/THIRD-PARTY/php/{name}"),
            bytes,
            mode: 0o644,
        });
    }
    entries.extend([
        Entry::File {
            path: format!("{root}/THIRD-PARTY/rust.txt"),
            bytes: rust_notices.to_vec(),
            mode: 0o644,
        },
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

/// The regular files of `directory`, by name.
fn regular_files(directory: &Path) -> DynResult<Vec<(String, Vec<u8>)>> {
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

/// The NOTICE text: the acknowledgments the shipped licenses ask for, and a
/// source and relink offer for every LGPL part.
///
/// # Errors
///
/// Refuses a library license outside [`ACCEPTED_LICENSES`] and
/// [`CUSTOM_LICENSED`], and LGPL parts without released sources.
fn notice(
    release: &Release,
    summary: &Value,
    licenses: &[(String, Vec<u8>)],
    sources: &[&str],
) -> DynResult<String> {
    let artifacts = summary["artifacts"]
        .as_object()
        .ok_or_else(|| io::Error::other("SUMMARY.json has no artifacts object"))?;
    let mut lgpl = Vec::new();
    for (name, entry) in artifacts {
        let license = entry["license"].as_str().unwrap_or_default();
        if license.starts_with("LGPL-") {
            lgpl.push(format!(
                "{name}, {license} (THIRD-PARTY/php/{name}_LICENSE.txt)"
            ));
        } else if !accepted(name, license) {
            return Err(
                io::Error::other(format!("{name} has the unaccepted license {license}")).into(),
            );
        }
    }
    for (file, bytes) in licenses {
        let text = String::from_utf8_lossy(bytes).to_ascii_uppercase();
        if let Some(path) = file.strip_prefix("php-src+")
            && (text.contains("GNU LESSER GENERAL PUBLIC LICENSE")
                || text.contains("GNU LIBRARY GENERAL PUBLIC LICENSE"))
        {
            lgpl.push(format!(
                "php-src {}, LGPL (THIRD-PARTY/php/{file})",
                path.rsplit_once('+')
                    .map_or(path, |(directory, _)| directory)
                    .replace('+', "/")
            ));
        }
    }

    let mut text = format!(
        "ripht {version} is MIT-licensed (LICENSE). Its source is {archive},\n\
         released with this tarball, and {REPOSITORY} at commit\n\
         {commit}.\n\
         \n\
         bin/ripht statically links PHP {php} and the libraries static-php-cli built\n\
         with it, under the licenses in THIRD-PARTY/php: SUMMARY.json lists each\n\
         library, a php-src+<path> file is the license of code php-src bundles at\n\
         <path>, and BUILD-LOCK.json names every exact source. The Rust crates and\n\
         standard library it links are listed with their licenses in\n\
         THIRD-PARTY/rust.txt.\n",
        version = release.version,
        archive = release.source_archive(),
        commit = release.commit,
        php = release.php_version,
    );
    let acknowledgments = acknowledgments(licenses);
    if !acknowledgments.is_empty() {
        text.push_str("\nThose licenses ask for these acknowledgments:\n");
        for acknowledgment in acknowledgments {
            text.push_str(&format!("\n  \"{acknowledgment}\"\n"));
        }
    }
    if !lgpl.is_empty() {
        if sources.is_empty() {
            return Err(
                io::Error::other("LGPL parts are linked but no sources are released").into(),
            );
        }
        text.push_str(
            "\nThese parts of bin/ripht are under the GNU Lesser General Public License:\n\n",
        );
        for part in &lgpl {
            text.push_str(&format!("  {part}\n"));
        }
        text.push_str("\nTheir exact sources are released with this tarball:\n\n");
        for source in sources {
            text.push_str(&format!("  {source}\n"));
        }
        text.push_str(&format!(
            "\nTo relink bin/ripht against a modified copy, build the PHP prefix from\n\
             .github/php-prefix/recipe.{platform}-{branch}.json in {archive} with the\n\
             modified source, then run `cargo build --release -p ripht-cli` with\n\
             RIPHT_PHP_SAPI_PREFIX naming that prefix.\n",
            platform = release.platform,
            branch = release.branch(),
            archive = release.source_archive(),
        ));
    }
    Ok(text)
}

/// Whether `library`'s `license` is one a release may link.
fn accepted(library: &str, license: &str) -> bool {
    ACCEPTED_LICENSES.contains(&license)
        || license == "Custom" && CUSTOM_LICENSED.contains(&library)
}

/// Every quoted "This product includes ..." clause in `licenses`, in file
/// order, each once and with its whitespace collapsed.
fn acknowledgments(licenses: &[(String, Vec<u8>)]) -> Vec<String> {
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
        (Some("linux"), Some("x86_64"), Some("gnu")) => Ok("linux-glibc-x86_64"),
        _ => Err(io::Error::other(format!(
            "no release platform for the link-plan target {target}"
        ))
        .into()),
    }
}

fn cli_version(workspace: &Path) -> DynResult<String> {
    let metadata = cargo_metadata::MetadataCommand::new()
        .manifest_path(workspace.join("Cargo.toml"))
        .no_deps()
        .exec()?;
    metadata
        .packages
        .iter()
        .find(|package| package.name.as_str() == "ripht-cli")
        .map(|package| package.version.to_string())
        .ok_or_else(|| io::Error::other("the workspace has no ripht-cli package").into())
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

    fn release() -> Release {
        Release {
            version: "0.3.0-beta.1".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            timestamp: 1_700_000_000,
            php_version: "8.5.12".to_string(),
            platform: "linux-glibc-x86_64",
        }
    }

    fn artifact(lgpl: bool) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("licenses")).unwrap();
        fs::create_dir(root.path().join("sources")).unwrap();
        let mut artifacts = serde_json::json!({
            "zlib": {"license": "Zlib-Custom"},
            "php-src": {"license": "PHP-3.01"},
        });
        fs::write(root.path().join("licenses/zlib_LICENSE.txt"), "zlib terms").unwrap();
        fs::write(
            root.path().join("licenses/php-src_LICENSE.txt"),
            "4. ... the following\n     acknowledgment:\n     \"This product includes PHP software, freely available from\n     <http://www.php.net/software/>\".\n",
        )
        .unwrap();
        fs::write(root.path().join("sources/php-8.5.12.tar.xz"), "php source").unwrap();
        if lgpl {
            artifacts["libiconv"] = serde_json::json!({"license": "LGPL-2.1-only"});
            fs::write(
                root.path().join("licenses/libiconv_LICENSE.txt"),
                "LGPL terms",
            )
            .unwrap();
            fs::write(
                root.path()
                    .join("licenses/php-src+ext+mbstring+libmbfl+LICENSE"),
                "GNU LESSER GENERAL PUBLIC LICENSE Version 2.1",
            )
            .unwrap();
            fs::write(
                root.path().join("sources/libiconv-1.18.tar.gz"),
                "iconv source",
            )
            .unwrap();
        }
        fs::write(
            root.path().join("licenses/SUMMARY.json"),
            serde_json::to_vec(&serde_json::json!({ "artifacts": artifacts })).unwrap(),
        )
        .unwrap();
        fs::write(
            root.path().join("stage.json"),
            serde_json::to_vec(&serde_json::json!({"build_lock": {"artifacts": [
                {"name": "libiconv", "location": "https://ftp.gnu.org/gnu/libiconv/", "sha256": "9a06"},
                {"name": "zlib", "location": "https://zlib.net/", "sha256": "38ef"},
            ]}}))
            .unwrap(),
        )
        .unwrap();
        root
    }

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

    #[test]
    fn the_tarball_holds_the_binary_the_php_name_and_the_notices() {
        let artifact = artifact(false);
        let entries = entries(
            &release(),
            b"binary",
            b"MIT",
            b"crates",
            artifact.path(),
            &regular_files(&artifact.path().join("sources")).unwrap(),
        )
        .unwrap();
        let bytes = tarball(&entries, release().timestamp).unwrap();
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
                file("R/NOTICE", 0o644),
                directory("R/THIRD-PARTY"),
                directory("R/THIRD-PARTY/php"),
                file("R/THIRD-PARTY/php/BUILD-LOCK.json", 0o644),
                file("R/THIRD-PARTY/php/SUMMARY.json", 0o644),
                file("R/THIRD-PARTY/php/php-src_LICENSE.txt", 0o644),
                file("R/THIRD-PARTY/php/zlib_LICENSE.txt", 0o644),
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

    #[test]
    fn the_same_inputs_give_the_same_bytes() {
        let artifact = artifact(true);
        let first = tarball(
            &entries(
                &release(),
                b"binary",
                b"MIT",
                b"crates",
                artifact.path(),
                &regular_files(&artifact.path().join("sources")).unwrap(),
            )
            .unwrap(),
            release().timestamp,
        )
        .unwrap();
        let second = tarball(
            &entries(
                &release(),
                b"binary",
                b"MIT",
                b"crates",
                artifact.path(),
                &regular_files(&artifact.path().join("sources")).unwrap(),
            )
            .unwrap(),
            release().timestamp,
        )
        .unwrap();
        assert_eq!(first, second);
    }

    fn artifact_notice(artifact: &Path, sources: &[&str]) -> DynResult<String> {
        let summary: Value =
            serde_json::from_slice(&fs::read(artifact.join("licenses/SUMMARY.json")).unwrap())
                .unwrap();
        notice(
            &release(),
            &summary,
            &regular_files(&artifact.join("licenses")).unwrap(),
            sources,
        )
    }

    #[test]
    fn every_lgpl_part_gets_its_released_source_and_a_relink_offer() {
        let artifact = artifact(true);
        let text = artifact_notice(
            artifact.path(),
            &["libiconv-1.18.tar.gz", "php-8.5.12.tar.xz"],
        )
        .unwrap();
        assert!(
            text.contains("  libiconv, LGPL-2.1-only (THIRD-PARTY/php/libiconv_LICENSE.txt)\n")
        );
        assert!(text.contains(
            "  php-src ext/mbstring/libmbfl, LGPL (THIRD-PARTY/php/php-src+ext+mbstring+libmbfl+LICENSE)\n"
        ));
        assert!(text.contains("  libiconv-1.18.tar.gz\n  php-8.5.12.tar.xz\n"));
        assert!(text.contains(".github/php-prefix/recipe.linux-glibc-x86_64-8.5.json in ripht-0.3.0-beta.1-source.tar.gz"));
        assert!(artifact_notice(artifact.path(), &[]).is_err());

        let permissive = self::artifact(false);
        let text = artifact_notice(permissive.path(), &["php-8.5.12.tar.xz"]).unwrap();
        assert!(!text.contains("Lesser General Public License"));
    }

    #[test]
    fn a_license_s_acknowledgment_is_quoted_once() {
        let artifact = artifact(false);
        fs::write(
            artifact.path().join("licenses/php-src+Zend+LICENSE"),
            "\"This product includes PHP software, freely available from <http://www.php.net/software/>\"",
        )
        .unwrap();
        let text = artifact_notice(artifact.path(), &[]).unwrap();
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
            fs::write(
                artifact.path().join("licenses/SUMMARY.json"),
                serde_json::to_vec(&serde_json::json!({"artifacts": {name: {"license": license}}}))
                    .unwrap(),
            )
            .unwrap();
            let error = artifact_notice(artifact.path(), &[])
                .unwrap_err()
                .to_string();
            assert!(error.contains(name), "{error}");
        }
        fs::write(
            artifact.path().join("licenses/SUMMARY.json"),
            serde_json::to_vec(&serde_json::json!({"artifacts": {"onig": {"license": "Custom"}}}))
                .unwrap(),
        )
        .unwrap();
        assert!(artifact_notice(artifact.path(), &[]).is_ok());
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
                serde_json::json!({"os": "linux", "arch": "x86_64", "env": "gnu"}),
                Some("linux-glibc-x86_64"),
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

    /// A repository holding one commit of `LICENSE`.
    fn repository() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("LICENSE"), "MIT terms").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "LICENSE"],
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
