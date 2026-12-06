use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use ripht_runtime_manifest::{PHP_SECURITY_FLOOR, PhpRelease, check_php_release, security_floor};

use crate::DynResult;

const PIN_DIRECTORIES: [&str; 2] = [".github/php-prefix", ".github/windows-php"];
const RELEASES_URL: &str = "https://www.php.net/releases/index.php?json&version=";
const PHP_SRC: &str = "https://github.com/php/php-src";

/// Compare the security floor and every tracked PHP pin with PHP's newest releases.
#[derive(Debug, Args)]
pub(crate) struct PhpSecurityFloor {
    /// Fail when a newer release exists than the floor or any pin.
    #[arg(long)]
    check: bool,
}

pub(crate) fn run(args: PhpSecurityFloor) -> DynResult<()> {
    let workspace = crate::workspace_root()?;
    let pins = tracked_pins(&workspace)?;
    let mut problems = Vec::new();

    for (branch, floor) in PHP_SECURITY_FLOOR {
        let latest = latest_release(branch)?;
        println!("{branch}: floor {floor}, newest release {latest}");
        problems.extend(branch_problems(branch, latest, &pins));
    }
    for (path, version) in &pins {
        println!("pin {version} in {}", path.display());
        if let Err(error) = check_php_release(version) {
            problems.push(format!("{}: {error}", path.display()));
        }
    }

    if problems.is_empty() {
        println!("php security floor ok");
        return Ok(());
    }
    for problem in &problems {
        eprintln!("{problem}");
    }
    if args.check {
        return Err(io::Error::other("RIPHT_PHP_SECURITY_FLOOR_STALE").into());
    }
    Ok(())
}

fn branch_problems(branch: &str, latest: PhpRelease, pins: &[(PathBuf, String)]) -> Vec<String> {
    let mut problems = Vec::new();
    let floor = security_floor(branch).expect("floor branch");
    if latest > floor {
        problems.push(format!(
            "RIPHT_PHP_SECURITY_FLOOR_STALE: PHP {latest} is released; raise the {branch} floor \
             from {floor} and every {branch} pin"
        ));
    }
    for (path, version) in pins {
        let Some(pin) = PhpRelease::parse(version) else {
            continue;
        };
        if pin.branch() == branch && pin < latest {
            problems.push(format!(
                "RIPHT_PHP_PIN_STALE: {} pins PHP {pin}; {latest} is released",
                path.display()
            ));
        }
    }
    problems
}

/// The newest release of `branch`: php.net's announced release once the branch
/// is generally available, otherwise its newest php-src pre-release tag.
fn latest_release(branch: &str) -> DynResult<PhpRelease> {
    let announced = fetch(&format!("{RELEASES_URL}{branch}"))?;
    if let Some(release) = announced_release(&announced) {
        return Ok(release);
    }
    let output = Command::new("git")
        .args(["ls-remote", "--tags", "--refs", PHP_SRC])
        .arg(format!("php-{branch}.*"))
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git ls-remote {PHP_SRC} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    newest_tag(&String::from_utf8_lossy(&output.stdout), branch)
        .ok_or_else(|| io::Error::other(format!("no php-{branch}.* release tag")).into())
}

fn fetch(url: &str) -> DynResult<String> {
    let output = Command::new("curl")
        .args(["-fsSL", "--max-time", "30", url])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "curl {url} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn announced_release(json: &str) -> Option<PhpRelease> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    PhpRelease::parse(value.get("version")?.as_str()?)
}

fn newest_tag(ls_remote: &str, branch: &str) -> Option<PhpRelease> {
    ls_remote
        .lines()
        .filter_map(|line| {
            line.split_whitespace()
                .nth(1)?
                .strip_prefix("refs/tags/php-")
        })
        .filter_map(PhpRelease::parse)
        .filter(|release| release.branch() == branch)
        .max()
}

/// Every PHP release the tracked recipes (`php_version`) and static-php-cli
/// craft files (`php-version:`) pin.
fn tracked_pins(workspace: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    let mut pins = Vec::new();
    for directory in PIN_DIRECTORIES {
        let mut paths = fs::read_dir(workspace.join(directory))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        paths.sort();
        for path in paths {
            let found = match path.extension().and_then(|extension| extension.to_str()) {
                Some("yml") => craft_pins(&fs::read_to_string(&path)?),
                Some("json") => vec![recipe_pin(&fs::read_to_string(&path)?).ok_or_else(|| {
                    io::Error::other(format!("{} declares no php_version", path.display()))
                })?],
                _ => continue,
            };
            let relative = path.strip_prefix(workspace).unwrap_or(&path).to_path_buf();
            pins.extend(found.into_iter().map(|pin| (relative.clone(), pin)));
        }
    }
    Ok(pins)
}

fn recipe_pin(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(value.get("php_version")?.as_str()?.to_string())
}

fn craft_pins(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim_start().strip_prefix("php-version:"))
        .map(|value| value.trim().trim_matches(['"', '\'']).to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> PhpRelease {
        PhpRelease::parse(version).unwrap()
    }

    #[test]
    fn announced_release_reads_php_net_json() {
        assert_eq!(
            announced_release(r#"{"announcement":true,"version":"8.5.12","date":"22 Oct 2026"}"#),
            Some(release("8.5.12"))
        );
        assert_eq!(announced_release(r#"{"error":"Unknown version"}"#), None);
        assert_eq!(announced_release("not json"), None);
    }

    #[test]
    fn newest_tag_orders_pre_releases_and_ignores_other_branches() {
        let output = "\
a\trefs/tags/php-8.6.0alpha1
b\trefs/tags/php-8.6.0RC4
c\trefs/tags/php-8.6.0beta3
d\trefs/tags/php-8.6.0RC10
e\trefs/tags/php-8.60.0
f\trefs/tags/php-8.6.0-dev
";
        assert_eq!(newest_tag(output, "8.6"), Some(release("8.6.0RC10")));
        assert_eq!(newest_tag(output, "8.5"), None);
    }

    #[test]
    fn tracked_pins_read_recipes_and_craft_files_in_order() {
        let workspace = tempfile::tempdir().unwrap();
        let recipes = workspace.path().join(".github/php-prefix");
        let windows = workspace.path().join(".github/windows-php");
        fs::create_dir_all(&recipes).unwrap();
        fs::create_dir_all(&windows).unwrap();
        fs::write(recipes.join("b.json"), r#"{"php_version":"8.5.12"}"#).unwrap();
        fs::write(recipes.join("a.json"), r#"{"php_version":"8.4.27"}"#).unwrap();
        fs::write(recipes.join("notes.txt"), "php-version: 8.0.0").unwrap();
        fs::write(windows.join("craft.yml"), "php-version: \"8.5.12\"\n").unwrap();

        assert_eq!(
            tracked_pins(workspace.path()).unwrap(),
            [
                (
                    PathBuf::from(".github/php-prefix/a.json"),
                    "8.4.27".to_string()
                ),
                (
                    PathBuf::from(".github/php-prefix/b.json"),
                    "8.5.12".to_string()
                ),
                (
                    PathBuf::from(".github/windows-php/craft.yml"),
                    "8.5.12".to_string()
                ),
            ]
        );
    }

    #[test]
    fn tracked_pins_refuse_a_missing_directory_or_an_unreadable_recipe() {
        let workspace = tempfile::tempdir().unwrap();
        let recipes = workspace.path().join(".github/php-prefix");
        fs::create_dir_all(&recipes).unwrap();
        assert!(
            tracked_pins(workspace.path()).is_err(),
            "windows-php is missing"
        );

        fs::create_dir_all(workspace.path().join(".github/windows-php")).unwrap();
        fs::write(recipes.join("broken.json"), "{").unwrap();
        let error = tracked_pins(workspace.path()).unwrap_err();
        assert!(error.to_string().contains("broken.json"), "{error}");
    }

    #[test]
    fn recipe_pin_reads_the_php_version() {
        assert_eq!(
            recipe_pin(r#"{"schema_version":1,"php_version":"8.4.27"}"#),
            Some("8.4.27".to_string())
        );
        assert_eq!(recipe_pin(r#"{"schema_version":1}"#), None);
    }

    #[test]
    fn craft_pins_read_quoted_and_bare_values() {
        let text =
            "php-version: \"8.5.12\"\nextensions: x\n  php-version: 8.4.27\nphp-versions: 1\n";
        assert_eq!(craft_pins(text), ["8.5.12", "8.4.27"]);
    }

    #[test]
    fn a_newer_release_than_the_floor_or_a_pin_is_a_problem() {
        let floor = security_floor("8.5").unwrap();
        let pins = vec![
            (PathBuf::from("a.yml"), floor.to_string()),
            (PathBuf::from("b.yml"), "8.4.28".to_string()),
        ];
        assert!(branch_problems("8.5", floor, &pins).is_empty());

        let next_patch = floor.version_id() % 100 + 1;
        let problems = branch_problems("8.5", release(&format!("8.5.{next_patch}")), &pins);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("RIPHT_PHP_SECURITY_FLOOR_STALE"));
        assert!(problems[1].starts_with("RIPHT_PHP_PIN_STALE: a.yml"));
    }
}
