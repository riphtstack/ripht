//! Deterministic source archives for the PHP beta packages.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use clap::Args;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::{DynResult, workspace_root};

const PACKAGES: [Package; 2] = [
    Package {
        composer_name: "ripht/ripht-php",
        directory: "php/ripht-php",
        archive_stem: "ripht-php",
        core_requirement: false,
    },
    Package {
        composer_name: "ripht/ripht-php-console",
        directory: "php/ripht-php-console",
        archive_stem: "ripht-php-console",
        core_requirement: true,
    },
];

#[derive(Debug, Args)]
pub(crate) struct PackageBeta {
    /// Package version written into each staged Composer manifest.
    #[arg(long)]
    version: String,

    /// New or empty directory that receives archives and checksums.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Debug, Args)]
pub(crate) struct CheckBeta {
    /// Directory holding the ZIPs from package-beta.
    #[arg(long)]
    dist: PathBuf,

    /// Composer executable running on a supported PHP.
    #[arg(long)]
    composer: PathBuf,
}

#[derive(Clone, Copy)]
struct Package {
    composer_name: &'static str,
    directory: &'static str,
    archive_stem: &'static str,
    core_requirement: bool,
}

#[derive(Serialize)]
struct SourceNotice<'a> {
    package: &'a str,
    version: &'a str,
    commit: &'a str,
    license: &'static str,
}

#[derive(Serialize)]
struct ReleaseManifest<'a> {
    version: &'a str,
    source_commit: &'a str,
    rust_git_revision: &'a str,
    artifacts: &'a [Artifact],
}

#[derive(Serialize)]
struct Artifact {
    package: &'static str,
    file: String,
    sha256: String,
    files: Vec<String>,
}

pub(crate) fn run(args: PackageBeta) -> DynResult<()> {
    validate_version(&args.version)?;

    let workspace = workspace_root()?;
    require_clean_tree(&workspace)?;
    let commit = git_output(&workspace, ["rev-parse", "HEAD"])?;

    fs::create_dir_all(&args.output)?;
    if fs::read_dir(&args.output)?.next().transpose()?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "package-beta output is not empty: {}",
                args.output.display()
            ),
        )
        .into());
    }
    let mut artifacts = Vec::new();

    for package in PACKAGES {
        artifacts.push(write_package(
            &workspace,
            &args.output,
            package,
            &args.version,
            &commit,
        )?);
    }

    artifacts.sort_by(|left, right| left.file.cmp(&right.file));
    for artifact in &artifacts {
        verify_archive(&args.output, &args.version, &commit, artifact)?;
    }
    write_checksums(&args.output, &artifacts)?;
    write_manifest(&args.output, &args.version, &commit, &artifacts)?;

    for artifact in &artifacts {
        println!("{}  {}", artifact.sha256, artifact.file);
    }
    println!("source commit  {commit}");

    Ok(())
}

pub(crate) fn check(args: CheckBeta) -> DynResult<()> {
    let dist = args.dist.canonicalize()?;
    let composer = args.composer.canonicalize()?;
    let scratch = tempfile::tempdir()?;
    let manifest: Value = serde_json::from_reader(File::open(dist.join("manifest.json"))?)?;
    let version = manifest["version"].as_str().unwrap_or_default();
    validate_version(version)?;

    for (name, packages) in [("core", &PACKAGES[..1]), ("console", PACKAGES.as_slice())] {
        let project = scratch.path().join(name);
        fs::create_dir(&project)?;
        let mut requirements = serde_json::Map::new();
        for package in packages {
            requirements.insert(package.composer_name.into(), json!(version));
        }
        let root = json!({
            "require": requirements,
            "repositories": [
                {"packagist.org": false},
                {"type": "artifact", "url": dist},
            ],
        });
        fs::write(project.join("composer.json"), serde_json::to_vec(&root)?)?;

        let status = Command::new(&composer)
            .args([
                "install",
                "--no-interaction",
                "--no-plugins",
                "--no-scripts",
                "--no-dev",
            ])
            .env("COMPOSER_DISABLE_NETWORK", "1")
            .env("COMPOSER_HOME", scratch.path().join("composer"))
            .current_dir(&project)
            .status()?;
        if !status.success() {
            return Err(
                io::Error::other(format!("{name} Composer install failed with {status}")).into(),
            );
        }

        let installed: Value =
            serde_json::from_reader(File::open(project.join("vendor/composer/installed.json"))?)?;
        let installed = installed["packages"]
            .as_array()
            .ok_or_else(|| io::Error::other("Composer did not record installed packages"))?;
        for package in packages {
            if !installed
                .iter()
                .any(|entry| entry["name"] == package.composer_name && entry["version"] == version)
            {
                return Err(io::Error::other(format!(
                    "{name} Composer install did not install {} {version}",
                    package.composer_name
                ))
                .into());
            }
        }
        println!("ok    {name} Composer install: {version}");
    }

    Ok(())
}

fn validate_version(version: &str) -> io::Result<()> {
    if version == "0.3.0-beta.1" {
        return Ok(());
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("package-beta only builds 0.3.0-beta.1, got {version}"),
    ))
}

fn require_clean_tree(workspace: &Path) -> io::Result<()> {
    let status = git_output(
        workspace,
        ["status", "--porcelain=v1", "--untracked-files=all"],
    )?;

    if status.is_empty() {
        return Ok(());
    }

    Err(io::Error::other(
        "package-beta requires a clean tree so every artifact has one exact source commit",
    ))
}

fn write_package(
    workspace: &Path,
    output: &Path,
    package: Package,
    version: &str,
    commit: &str,
) -> DynResult<Artifact> {
    let mut files = tracked_package_files(workspace, commit, package)?;
    let composer_path = Path::new(package.directory).join("composer.json");
    let composer = staged_composer(
        &git_blob(workspace, commit, &composer_path)?,
        package,
        version,
    )?;
    let notice = serde_json::to_vec_pretty(&SourceNotice {
        package: package.composer_name,
        version,
        commit,
        license: "MIT",
    })?;
    let file_name = format!("{}-{version}.zip", package.archive_stem);
    let archive_path = output.join(&file_name);
    let archive = File::create(&archive_path)?;
    let mut writer = ZipWriter::new(archive);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);
    let mut archived = Vec::new();

    for source in files.drain(..) {
        let relative = source
            .strip_prefix(package.directory)?
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = if source == composer_path {
            composer.clone()
        } else {
            git_blob(workspace, commit, &source)?
        };

        writer.start_file(&relative, options)?;
        writer.write_all(&bytes)?;
        archived.push(relative);
    }

    writer.start_file("LICENSE", options)?;
    writer.write_all(&git_blob(workspace, commit, Path::new("LICENSE"))?)?;
    archived.push("LICENSE".to_owned());

    writer.start_file("SOURCE.json", options)?;
    writer.write_all(&notice)?;
    archived.push("SOURCE.json".to_owned());
    writer.finish()?.sync_all()?;

    archived.sort();

    Ok(Artifact {
        package: package.composer_name,
        file: file_name,
        sha256: sha256(&archive_path)?,
        files: archived,
    })
}

fn tracked_package_files(
    workspace: &Path,
    commit: &str,
    package: Package,
) -> io::Result<Vec<PathBuf>> {
    let output = Command::new("git")
        .args([
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            commit,
            "--",
            package.directory,
        ])
        .current_dir(workspace)
        .output()?;

    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git ls-tree failed with {}",
            output.status
        )));
    }

    let mut files = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| PathBuf::from(String::from_utf8_lossy(bytes).into_owned()))
        .filter(|path| exported(path, package.directory))
        .collect::<Vec<_>>();

    files.sort();
    Ok(files)
}

fn exported(path: &Path, directory: &str) -> bool {
    let Ok(relative) = path.strip_prefix(directory) else {
        return false;
    };

    !relative.components().any(|component| match component {
        Component::Normal(name) => {
            let name = name.to_string_lossy();
            name.starts_with('.')
                || matches!(
                    name.as_ref(),
                    "bin" | "composer.lock" | "tests" | "vendor" | "STATUS.md" | "VERDICT.txt"
                )
        }
        _ => false,
    })
}

fn staged_composer(bytes: &[u8], package: Package, version: &str) -> DynResult<Vec<u8>> {
    let mut manifest: Value = serde_json::from_slice(bytes)?;
    let object = manifest.as_object_mut().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "composer.json is not an object")
    })?;

    object.insert("version".to_owned(), Value::String(version.to_owned()));

    // Composer reads these only for the root package, and they name files the archive leaves out.
    for key in [
        "autoload-dev",
        "scripts",
        "scripts-aliases",
        "scripts-descriptions",
    ] {
        object.remove(key);
    }

    if package.core_requirement {
        let require = object
            .get_mut("require")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "require is not an object")
            })?;

        require.insert(
            "ripht/ripht-php".to_owned(),
            Value::String(version.to_owned()),
        );
        object.remove("repositories");
    }

    canonical_json(&mut manifest);
    let mut bytes = serde_json::to_vec_pretty(&manifest)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn canonical_json(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(canonical_json),
        Value::Object(object) => {
            let old = std::mem::take(object);
            let mut entries = old.into_iter().collect::<Vec<_>>();

            entries.sort_by(|left, right| left.0.cmp(&right.0));
            for (key, mut value) in entries {
                canonical_json(&mut value);
                object.insert(key, value);
            }
        }
        _ => {}
    }
}

fn sha256(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];

    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }

    Ok(format!("{:x}", digest.finalize()))
}

fn verify_archive(
    output: &Path,
    version: &str,
    commit: &str,
    artifact: &Artifact,
) -> DynResult<()> {
    let file = File::open(output.join(&artifact.file))?;
    let mut archive = ZipArchive::new(file)?;
    archive.validate_header_consistency()?;
    let mut names = archive.file_names().collect::<Result<Vec<_>, _>>()?;

    names.sort();
    if names != artifact.files {
        return Err(io::Error::other(format!(
            "{} contents differ from its manifest",
            artifact.file
        ))
        .into());
    }

    let composer: Value = serde_json::from_reader(archive.by_name("composer.json")?)?;
    if composer["name"] != artifact.package || composer["version"] != version {
        return Err(io::Error::other(format!(
            "{} has the wrong Composer identity or version",
            artifact.file
        ))
        .into());
    }
    if artifact.package == "ripht/ripht-php-console"
        && (composer["require"]["ripht/ripht-php"] != version
            || composer.get("repositories").is_some())
    {
        return Err(io::Error::other(
            "the console artifact must require the exact core version without a repository",
        )
        .into());
    }

    let license = {
        let mut contents = String::new();

        archive.by_name("LICENSE")?.read_to_string(&mut contents)?;
        contents
    };
    if !license.starts_with("MIT License\n\nCopyright (c) 2026 Jonathan Havens\n") {
        return Err(io::Error::other(format!(
            "{} has an incorrect MIT license notice",
            artifact.file
        ))
        .into());
    }

    let notice: Value = serde_json::from_reader(archive.by_name("SOURCE.json")?)?;
    if notice["package"] != artifact.package
        || notice["version"] != version
        || notice["commit"] != commit
        || notice["license"] != "MIT"
    {
        return Err(
            io::Error::other(format!("{} has incorrect source evidence", artifact.file)).into(),
        );
    }

    Ok(())
}

fn write_checksums(output: &Path, artifacts: &[Artifact]) -> io::Result<()> {
    let mut contents = String::new();

    for artifact in artifacts {
        contents.push_str(&format!("{}  {}\n", artifact.sha256, artifact.file));
    }

    fs::write(output.join("SHA256SUMS"), contents)
}

fn write_manifest(
    output: &Path,
    version: &str,
    commit: &str,
    artifacts: &[Artifact],
) -> DynResult<()> {
    let manifest = ReleaseManifest {
        version,
        source_commit: commit,
        rust_git_revision: commit,
        artifacts,
    };
    let mut bytes = serde_json::to_vec_pretty(&manifest)?;

    bytes.push(b'\n');
    fs::write(output.join("manifest.json"), bytes)?;
    Ok(())
}

fn git_output<const N: usize>(workspace: &Path, arguments: [&str; N]) -> io::Result<String> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(workspace)
        .output()?;

    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git failed with {}",
            output.status
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_blob(workspace: &Path, commit: &str, path: &Path) -> io::Result<Vec<u8>> {
    let object = format!("{commit}:{}", path.to_string_lossy().replace('\\', "/"));
    let output = Command::new("git")
        .args(["cat-file", "blob", &object])
        .current_dir(workspace)
        .output()?;

    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git cat-file failed for {} with {}",
            path.display(),
            output.status
        )));
    }

    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::{Package, canonical_json, exported, staged_composer, validate_version};
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn beta_version_is_fixed() {
        assert!(validate_version("0.3.0-beta.1").is_ok());
        assert!(validate_version("0.3.0-beta.2").is_err());
    }

    #[test]
    fn export_rules_remove_development_and_hidden_files() {
        assert!(exported(
            Path::new("php/ripht-php/src/Runtime.php"),
            "php/ripht-php"
        ));
        assert!(!exported(
            Path::new("php/ripht-php/tests/runtime.php"),
            "php/ripht-php"
        ));
        assert!(!exported(
            Path::new("php/ripht-php/.gitattributes"),
            "php/ripht-php"
        ));
        assert!(!exported(
            Path::new("php/ripht-php/composer.lock"),
            "php/ripht-php"
        ));
    }

    #[test]
    fn export_rules_ship_the_contracts_and_not_the_status_logs() {
        for contract in ["CONTRACT.md", "SURFACE.md"] {
            assert!(exported(
                &Path::new("php/ripht-php").join(contract),
                "php/ripht-php"
            ));
        }
        assert!(exported(
            Path::new("php/ripht-php-console/CONSOLE-SURFACE.md"),
            "php/ripht-php-console"
        ));
        for log in ["STATUS.md", "VERDICT.txt"] {
            assert!(!exported(
                &Path::new("php/ripht-php").join(log),
                "php/ripht-php"
            ));
        }
    }

    #[test]
    fn canonical_json_sorts_nested_objects() {
        let mut value = json!({"z": {"b": 2, "a": 1}, "a": 0});

        canonical_json(&mut value);

        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"{"a":0,"z":{"a":1,"b":2}}"#
        );
    }

    #[test]
    fn console_artifact_has_an_exact_core_requirement_and_no_path_repository() {
        let manifest = br#"{"name":"ripht/ripht-php-console","require":{"ripht/ripht-php":"*"},"repositories":[{"type":"path"}]}"#;
        let package = Package {
            composer_name: "ripht/ripht-php-console",
            directory: "php/ripht-php-console",
            archive_stem: "ripht-php-console",
            core_requirement: true,
        };
        let manifest: serde_json::Value =
            serde_json::from_slice(&staged_composer(manifest, package, "0.3.0-beta.1").unwrap())
                .unwrap();

        assert_eq!(manifest["version"], "0.3.0-beta.1");
        assert_eq!(manifest["require"]["ripht/ripht-php"], "0.3.0-beta.1");
        assert!(manifest.get("repositories").is_none());
    }

    #[test]
    fn staged_manifest_ships_no_root_only_entries() {
        let manifest = br#"{
            "name": "ripht/ripht-php",
            "autoload": {"psr-4": {"Ripht\\": "src/"}},
            "autoload-dev": {"psr-4": {"Ripht\\Tests\\": "tests/"}},
            "scripts": {"test": "@php tests/run.php", "example": "bin/ripht run examples/plain_app.php"},
            "scripts-aliases": {"test": ["check"]},
            "scripts-descriptions": {"test": "Run every stage."}
        }"#;
        let package = Package {
            composer_name: "ripht/ripht-php",
            directory: "php/ripht-php",
            archive_stem: "ripht-php",
            core_requirement: false,
        };
        let manifest: serde_json::Value =
            serde_json::from_slice(&staged_composer(manifest, package, "0.3.0-beta.1").unwrap())
                .unwrap();

        assert_eq!(
            manifest,
            json!({
                "autoload": {"psr-4": {"Ripht\\": "src/"}},
                "name": "ripht/ripht-php",
                "version": "0.3.0-beta.1"
            })
        );
    }
}
