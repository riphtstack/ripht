//! Workspace verification and release tooling.

use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
    process::Command,
};

use cargo_metadata::MetadataCommand;
use clap::{Parser, Subcommand};

mod composer;
#[cfg(unix)]
mod examples;
mod php_security_floor;
mod prefix_check;
#[cfg(unix)]
mod release_check;
mod release_package;
mod test_suite;

const MINIMAL_CONSUMER_MANIFEST: &str = "tests/minimal-consumer/Cargo.toml";
const DOCS_CHECK_TARGET_DIR: &str = "target/xtask-docs-check";
const PRODUCTION_PACKAGES: [(&str, &str); 13] = [
    ("ripht", "crates/ripht/Cargo.toml"),
    ("ripht-app", "crates/ripht-app/Cargo.toml"),
    ("ripht-build", "crates/ripht-build/Cargo.toml"),
    ("ripht-cli", "crates/ripht-cli/Cargo.toml"),
    ("ripht-composer", "crates/ripht-composer/Cargo.toml"),
    ("ripht-console", "crates/ripht-console/Cargo.toml"),
    ("ripht-php-protocol", "crates/ripht-php-protocol/Cargo.toml"),
    ("ripht-php-ast", "crates/ripht-php-ast/Cargo.toml"),
    (
        "ripht-runtime-manifest",
        "crates/ripht-runtime-manifest/Cargo.toml",
    ),
    ("ripht-php-sapi", "crates/ripht-php-sapi/Cargo.toml"),
    ("ripht-php-worker", "crates/ripht-php-worker/Cargo.toml"),
    ("ripht-host", "crates/ripht-host/Cargo.toml"),
    ("ripht-terminal", "crates/ripht-terminal/Cargo.toml"),
];

type DynResult<T> = Result<T, Box<dyn Error>>;

#[derive(Debug, Parser)]
#[command(about = "Ripht workspace automation")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Refuse a PHP prefix holding GNU libiconv or code for a newer macOS than its target.
    CheckPrefix(prefix_check::CheckPrefix),
    /// Check a packaged release tarball the way its users run it.
    #[cfg(unix)]
    CheckRelease(release_check::CheckRelease),
    /// Validate every production crate from the cohesive workspace root.
    CheckWorkspace,
    /// Compare the Composer in `ripht-composer` with Composer's newest release.
    Composer(composer::Composer),
    /// Compare the PHP security floor and pins with PHP's newest releases.
    PhpSecurityFloor(php_security_floor::PhpSecurityFloor),
    /// Package a built `ripht` and its PHP prefix as a release tarball.
    #[cfg(unix)]
    PackageRelease(release_package::PackageRelease),
    /// Package a built Windows `ripht.exe` and its PHP prefix as release zips.
    PackageWindowsRelease(release_package::PackageWindowsRelease),
    /// Run the examples of the crates that link PHP, and stop at the first that fails.
    #[cfg(unix)]
    RunExamples,
    /// Run `cargo test` on one test thread, and report whether Windows started what failed.
    TestSuite(test_suite::TestSuite),
}

fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> DynResult<()> {
    match cli.command {
        Task::CheckPrefix(args) => prefix_check::run(args),
        #[cfg(unix)]
        Task::CheckRelease(args) => release_check::run(args),
        Task::CheckWorkspace => run_check_workspace(),
        Task::Composer(args) => composer::run(args),
        Task::PhpSecurityFloor(args) => php_security_floor::run(args),
        #[cfg(unix)]
        Task::PackageRelease(args) => release_package::run(args),
        Task::PackageWindowsRelease(args) => release_package::run_windows(args),
        #[cfg(unix)]
        Task::RunExamples => examples::run(),
        Task::TestSuite(args) => test_suite::run(args),
    }
}

fn run_check_workspace() -> DynResult<()> {
    let workspace = workspace_root()?;
    let mut command = MetadataCommand::new();
    command
        .current_dir(&workspace)
        .no_deps()
        .other_options(vec!["--locked".to_owned(), "--offline".to_owned()]);
    let metadata = command.exec()?;
    let workspace_manifests = metadata
        .workspace_packages()
        .iter()
        .map(|package| (package.name.as_ref(), package.manifest_path.as_std_path()))
        .collect::<Vec<_>>();
    validate_workspace_layout(&workspace, &workspace_manifests)?;

    run_cargo(
        &workspace,
        &[
            "check",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--locked",
            "--offline",
        ],
    )?;
    run_minimal_consumer_matrix(&workspace)?;
    run_pure_extension_gates(&workspace)?;
    eprintln!(
        "workspace ok: {}",
        PRODUCTION_PACKAGES.map(|(name, _)| name).join(", ")
    );
    Ok(())
}

fn validate_workspace_layout(workspace: &Path, manifests: &[(&str, &Path)]) -> DynResult<()> {
    let root_lock = workspace.join("Cargo.lock");
    if !root_lock.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cohesive workspace is missing its root Cargo.lock",
        )
        .into());
    }

    let consumer_manifest = workspace.join(MINIMAL_CONSUMER_MANIFEST);
    let consumer_lock = consumer_manifest
        .parent()
        .expect("minimal consumer manifest has a parent")
        .join("Cargo.lock");
    for path in [&consumer_manifest, &consumer_lock] {
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("independent minimal consumer is missing {}", path.display()),
            )
            .into());
        }
    }

    if manifests
        .iter()
        .any(|(_, manifest)| manifest_path_matches(&manifest.to_string_lossy(), &consumer_manifest))
    {
        return Err(io::Error::other(
            "minimal consumer must be excluded from the cohesive workspace",
        )
        .into());
    }

    for (name, relative_manifest) in PRODUCTION_PACKAGES {
        let expected_manifest = workspace.join(relative_manifest);
        let matches = manifests
            .iter()
            .filter(|(actual_name, actual_manifest)| {
                *actual_name == name
                    && manifest_path_matches(&actual_manifest.to_string_lossy(), &expected_manifest)
            })
            .count();
        if matches != 1 {
            return Err(io::Error::other(format!(
                "workspace must contain exactly one {name} package at {relative_manifest}"
            ))
            .into());
        }

        let nested_lock = expected_manifest
            .parent()
            .expect("production manifest has a parent")
            .join("Cargo.lock");
        if nested_lock.is_file() {
            return Err(io::Error::other(format!(
                "nested lockfile is forbidden: {}",
                nested_lock.display()
            ))
            .into());
        }
    }
    Ok(())
}

fn run_cargo(directory: &Path, args: &[&str]) -> DynResult<()> {
    let status = Command::new("cargo")
        .current_dir(directory)
        .args(args)
        .env("CARGO_TARGET_DIR", directory.join(DOCS_CHECK_TARGET_DIR))
        .env("DOCS_RS", "1")
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("cargo {:?} failed with {status}", args)).into())
    }
}

fn run_minimal_consumer_matrix(workspace: &Path) -> DynResult<()> {
    // The consumer resolves from its own lock; the offline checks below need
    // its packages downloaded, not only the workspace's.
    run_cargo(
        workspace,
        &[
            "fetch",
            "--locked",
            "--manifest-path",
            MINIMAL_CONSUMER_MANIFEST,
        ],
    )?;
    let manifest = workspace.join(MINIMAL_CONSUMER_MANIFEST);
    let target = workspace.join(DOCS_CHECK_TARGET_DIR);
    let matrix: &[(&str, &[&str], &[&str])] = &[
        (
            "none",
            &["--no-default-features"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "app",
            &["--no-default-features", "--features", "app"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "ast",
            &["--no-default-features", "--features", "ast"],
            &[
                "ripht-app",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "env",
            &["--no-default-features", "--features", "env"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "run",
            &["--no-default-features", "--features", "run"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "embed",
            &["--no-default-features", "--features", "embed"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "transform",
            &["--no-default-features", "--features", "transform"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "runtime",
            &["--no-default-features", "--features", "runtime"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "extension",
            &["--no-default-features", "--features", "extension"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "process",
            &["--no-default-features", "--features", "process"],
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "watch",
            &["--no-default-features", "--features", "watch"],
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "terminal",
            &["--no-default-features", "--features", "terminal"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
            ],
        ),
        (
            "build-contract",
            &["--no-default-features", "--features", "build-contract"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "php-build",
            &["--no-default-features", "--features", "php-build"],
            &[
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "serve",
            &["--no-default-features", "--features", "serve"],
            &["ripht-php-ast"],
        ),
        (
            "native",
            &["--no-default-features", "--features", "native"],
            // `native` carries the PHP-runtime floor, whose process-events
            // natives sit on `ripht-host`'s process layer without its `http` feature.
            // `ripht-php-sapi` depends on `ripht-runtime-manifest`, so this row allows it.
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-worker",
            ],
        ),
        (
            "private-process-events",
            &[
                "--no-default-features",
                "--features",
                "private-process-events",
            ],
            &[
                "axum",
                "hyper",
                "tower",
                "ripht-php-protocol",
                "ripht-runtime-manifest",
                "ripht-app",
                "ripht-php-ast",
                "ripht-php-sapi",
                "ripht-php-worker",
            ],
        ),
        (
            "default",
            &[],
            &[
                "ripht-host",
                "axum",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "build",
            &["--no-default-features", "--features", "build"],
            &[
                "ripht-php-ast",
                "ripht-host",
                "axum",
                "ripht-php-sapi",
                "ripht-php-worker",
                "ripht-php-protocol",
            ],
        ),
        (
            "full",
            &["--no-default-features", "--features", "full"],
            &[],
        ),
        (
            "consumer-contract",
            &["--no-default-features", "--features", "consumer-contract"],
            &[],
        ),
    ];

    for &(name, features, forbidden_packages) in matrix {
        let status = Command::new("cargo")
            .current_dir(workspace)
            .args(["check", "--locked", "--offline", "--manifest-path"])
            .arg(&manifest)
            .args(features)
            .env("CARGO_TARGET_DIR", &target)
            .env("DOCS_RS", "1")
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "minimal consumer {name} feature check failed with {status}"
            ))
            .into());
        }

        let mut forbidden_packages = forbidden_packages.to_vec();
        if !matches!(name, "build" | "embed" | "full" | "php-build" | "serve") {
            forbidden_packages.push("ripht-build");
        }
        if name != "full" {
            forbidden_packages.push("ripht-composer");
        }
        if !matches!(name, "terminal" | "full" | "consumer-contract") {
            forbidden_packages.push("ripht-terminal");
        }
        assert_minimal_consumer_closure(workspace, &manifest, features, &forbidden_packages)?;
    }
    assert_minimal_consumer_full_features(workspace, &manifest)?;

    Ok(())
}

/// Runs the extension registry without a PHP prefix: the pure example, the pure
/// registry test target, then the independent consumer's own tests with only the
/// `extension` feature.
///
/// The registry test target is the only place the `CapabilityNotCompiled` cases
/// (`cfg(not(feature = "serve"))` and `cfg(not(feature = "native"))`)
/// compile and run.
fn run_pure_extension_gates(workspace: &Path) -> DynResult<()> {
    run_cargo(
        workspace,
        &[
            "run",
            "-p",
            "ripht",
            "--example",
            "engine_extension",
            "--no-default-features",
            "--features",
            "extension",
            "--locked",
            "--offline",
        ],
    )?;
    eprintln!("extension example ok: engine_extension ran without a PHP prefix");

    run_cargo(
        workspace,
        &[
            "test",
            "-p",
            "ripht",
            "--no-default-features",
            "--features",
            "extension",
            "--test",
            "engine_extension",
            "--locked",
            "--offline",
            "--",
            "--test-threads=1",
        ],
    )?;
    eprintln!("extension registry tests ok: engine_extension passed with only `extension`");

    run_cargo(
        workspace,
        &[
            "test",
            "--manifest-path",
            MINIMAL_CONSUMER_MANIFEST,
            "--no-default-features",
            "--features",
            "extension",
            "--locked",
            "--offline",
        ],
    )?;
    eprintln!("extension consumer tests ok: minimal consumer passed with only `extension`");

    Ok(())
}

fn assert_minimal_consumer_full_features(workspace: &Path, manifest: &Path) -> DynResult<()> {
    let output = Command::new("cargo")
        .current_dir(workspace)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--offline",
            "--manifest-path",
        ])
        .arg(manifest)
        .args(["--no-default-features", "--features", "full"])
        .env("DOCS_RS", "1")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "minimal consumer full feature metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }

    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let package = metadata["packages"]
        .as_array()
        .and_then(|packages| packages.iter().find(|package| package["name"] == "ripht"))
        .ok_or_else(|| io::Error::other("minimal consumer did not resolve ripht"))?;
    let package_id = package["id"]
        .as_str()
        .ok_or_else(|| io::Error::other("resolved ripht package has no identity"))?;
    let features = metadata["resolve"]["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["id"] == package_id))
        .and_then(|node| node["features"].as_array())
        .ok_or_else(|| io::Error::other("resolved ripht package has no feature list"))?;

    for required in [
        "full",
        "app",
        "ast",
        "env",
        "extension",
        "serve",
        "php-build",
        "build",
        "build-contract",
        "native",
        "run",
        "runtime",
        "process",
        "terminal",
        "transform",
        "watch",
    ] {
        if !features.iter().any(|feature| feature == required) {
            return Err(io::Error::other(format!("ripht full did not enable {required}")).into());
        }
    }

    if features
        .iter()
        .any(|feature| feature == "private-process-events")
    {
        return Err(
            io::Error::other("ripht full unexpectedly enabled private-process-events").into(),
        );
    }

    Ok(())
}

fn assert_minimal_consumer_closure(
    workspace: &Path,
    manifest: &Path,
    features: &[&str],
    forbidden_packages: &[&str],
) -> DynResult<()> {
    if forbidden_packages.is_empty() {
        return Ok(());
    }

    let output = Command::new("cargo")
        .current_dir(workspace)
        .args(["tree", "--locked", "--offline", "--manifest-path"])
        .arg(manifest)
        .args(features)
        // A consumer resolves its library's normal and build dependencies; the
        // consumer test crate's own dev-dependencies never reach it.
        .args(["--edges", "normal,build"])
        .args(["--prefix", "none", "--format", "{p}"])
        .env("DOCS_RS", "1")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "minimal consumer dependency closure failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }

    let tree = String::from_utf8(output.stdout)?;
    for package in forbidden_packages {
        if tree.lines().any(|line| {
            line.split_ascii_whitespace()
                .next()
                .is_some_and(|name| name == *package)
        }) {
            return Err(io::Error::other(format!(
                "minimal consumer unexpectedly resolved {package}"
            ))
            .into());
        }
    }

    Ok(())
}

fn manifest_path_matches(actual: &str, expected: &Path) -> bool {
    let actual = normalize_manifest_path(actual);
    let expected = normalize_manifest_path(&expected.to_string_lossy());
    actual == expected
        || matches!(
            (actual.canonicalize(), expected.canonicalize()),
            (Ok(actual), Ok(expected)) if actual == expected
        )
}

fn normalize_manifest_path(path: &str) -> PathBuf {
    PathBuf::from(path.replace('\\', "/"))
}

fn workspace_root() -> DynResult<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("xtask has no workspace parent").into())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn workspace_layout(root: &Path) -> Vec<(&'static str, PathBuf)> {
        fs::write(root.join("Cargo.lock"), b"").unwrap();

        let consumer = root.join("tests/minimal-consumer");
        fs::create_dir_all(&consumer).unwrap();
        fs::write(consumer.join("Cargo.toml"), b"[workspace]\n").unwrap();
        fs::write(consumer.join("Cargo.lock"), b"").unwrap();

        PRODUCTION_PACKAGES
            .iter()
            .map(|(name, relative)| {
                let manifest = root.join(relative);
                fs::create_dir_all(manifest.parent().unwrap()).unwrap();
                fs::write(&manifest, b"[package]\n").unwrap();
                (*name, manifest)
            })
            .collect()
    }

    #[test]
    fn workspace_manifest_paths_normalize_windows_separators() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = temp.path().join("ripht-php-worker").join("Cargo.toml");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, b"[package]\n").unwrap();

        let windows_path = manifest.to_string_lossy().replace('/', "\\");
        assert!(manifest_path_matches(&windows_path, &manifest));
    }

    #[test]
    fn workspace_manifest_paths_reject_other_manifests() {
        let temp = tempfile::tempdir().unwrap();
        let expected = temp.path().join("ripht-php-worker").join("Cargo.toml");
        let other = temp.path().join("ripht-php-sapi").join("Cargo.toml");
        fs::create_dir_all(expected.parent().unwrap()).unwrap();
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&expected, b"[package]\n").unwrap();
        fs::write(&other, b"[package]\n").unwrap();

        assert!(!manifest_path_matches(other.to_str().unwrap(), &expected));
    }

    #[test]
    fn workspace_manifest_paths_reject_two_missing_paths() {
        let temp = tempfile::tempdir().unwrap();
        let expected = temp.path().join("missing-a/Cargo.toml");
        let other = temp.path().join("missing-b/Cargo.toml");

        assert!(!manifest_path_matches(other.to_str().unwrap(), &expected));
    }

    #[test]
    fn workspace_layout_requires_all_production_packages() {
        let temp = tempfile::tempdir().unwrap();
        let manifests = workspace_layout(temp.path());
        let borrowed = manifests
            .iter()
            .map(|(name, manifest)| (*name, manifest.as_path()))
            .collect::<Vec<_>>();

        validate_workspace_layout(temp.path(), &borrowed).unwrap();
        let error =
            validate_workspace_layout(temp.path(), &borrowed[..borrowed.len() - 1]).unwrap_err();
        assert!(error.to_string().contains("ripht-terminal"));
    }

    #[test]
    fn workspace_layout_rejects_nested_lockfiles() {
        let temp = tempfile::tempdir().unwrap();
        let manifests = workspace_layout(temp.path());
        fs::write(manifests[2].1.parent().unwrap().join("Cargo.lock"), b"").unwrap();
        let borrowed = manifests
            .iter()
            .map(|(name, manifest)| (*name, manifest.as_path()))
            .collect::<Vec<_>>();

        let error = validate_workspace_layout(temp.path(), &borrowed).unwrap_err();
        assert!(error.to_string().contains("nested lockfile is forbidden"));
    }

    #[test]
    fn workspace_layout_rejects_minimal_consumer_membership() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifests = workspace_layout(temp.path());
        manifests.push((
            "ripht-minimal-consumer",
            temp.path().join(MINIMAL_CONSUMER_MANIFEST),
        ));
        let borrowed = manifests
            .iter()
            .map(|(name, manifest)| (*name, manifest.as_path()))
            .collect::<Vec<_>>();

        let error = validate_workspace_layout(temp.path(), &borrowed).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("minimal consumer must be excluded")
        );
    }
}
