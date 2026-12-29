use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use ripht_runtime_manifest::{PHP_SECURITY_FLOOR, PhpRelease, ensure_php_release, security_floor};

use crate::DynResult;

const PIN_DIRECTORIES: [&str; 2] = [".github/php-prefix", ".github/windows-php"];
const PINNED_WORKFLOWS: [&str; 2] = [".github/workflows/ci.yml", ".github/workflows/release.yml"];
/// Files that keep the releases they name: history, captured output,
/// measurements, and an example that tells two releases apart.
const KEPT_FILES: [&str; 6] = [
    ":!*CHANGELOG.md",
    ":!*/fixtures/*",
    ":!*.lock",
    ":!docs/*",
    ":!crates/ripht-cli/README.md",
    ":!crates/ripht-runtime-manifest/src/build_selection.rs",
];
const RELEASES_URL: &str = "https://www.php.net/releases/index.php?json&version=";
const PHP_SRC: &str = "https://github.com/php/php-src";

/// Compare the security floor and every tracked PHP pin with PHP's newest releases.
#[derive(Debug, Args)]
pub(crate) struct PhpSecurityFloor {
    /// Fail when a newer release exists than the floor or any pin.
    #[arg(long)]
    check: bool,
    /// Raise the floor, every pin and each tracked file that names them.
    #[arg(long, conflicts_with = "check")]
    update: bool,
    /// Read php.net's responses from a JSON file keyed by branch, not from php.net.
    #[arg(long, value_name = "FILE")]
    releases: Option<PathBuf>,
}

pub(crate) fn run(args: PhpSecurityFloor) -> DynResult<()> {
    let workspace = crate::workspace_root()?;
    let releases = args.releases.as_deref();
    if args.update {
        return update(&workspace, releases);
    }
    let pins = tracked_pins(&workspace)?;
    let mut problems = Vec::new();

    for (branch, floor) in PHP_SECURITY_FLOOR {
        let latest = latest_release(branch, releases)?;
        println!("{branch}: floor {floor}, newest release {latest}");
        problems.extend(branch_problems(branch, latest, &pins));
    }
    for (path, version) in &pins {
        println!("pin {version} in {}", path.display());
        if let Err(error) = ensure_php_release(version) {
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

/// Raises the floor, every pin and each tracked file that names them to PHP's
/// newest releases, except in [`KEPT_FILES`].
fn update(workspace: &Path, releases: Option<&Path>) -> DynResult<()> {
    let raises = pending_raises(workspace, releases)?;
    if raises.is_empty() {
        return Ok(());
    }

    let mut grep = Command::new("git");
    grep.arg("-C").arg(workspace).args(["grep", "-lIzF"]);
    for old in raises.keys() {
        grep.args(["-e", old]);
    }
    let output = grep.args(["--", "."]).args(KEPT_FILES).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git grep failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    for path in String::from_utf8(output.stdout)?.split_terminator('\0') {
        let path = workspace.join(path);
        let text = fs::read_to_string(&path)?;
        fs::write(&path, raise(&text, &raises))?;
    }
    Ok(())
}

/// Each release, `PHP_VERSION_ID` and php-src checksum that a newer release
/// replaces, with its replacement.
fn pending_raises(
    workspace: &Path,
    releases: Option<&Path>,
) -> DynResult<BTreeMap<String, String>> {
    let pins = tracked_pins(workspace)?;
    let named = named_releases(workspace, &pins)?;
    let mut raises = BTreeMap::new();
    for (branch, floor) in PHP_SECURITY_FLOOR {
        let floor = PhpRelease::parse(floor).expect("floor release");
        let response = announcement(branch, releases)?;
        let Some(latest) = announced_release(&response, branch) else {
            if floor.is_general_availability() {
                return Err(io::Error::other(format!(
                    "php.net's response names no release of PHP {branch}"
                ))
                .into());
            }
            println!("{branch}: php.net announces no release; raise a pre-release pin by hand");
            continue;
        };
        let mut stale = named.clone();
        stale.retain(|release| release.branch() == branch && *release < latest);
        if stale.is_empty() {
            println!("{branch}: {latest} is the newest release");
            continue;
        }
        // The raised floor refuses the releases it skips, and tests name some.
        stale.extend(
            (floor.version_id()..latest.version_id())
                .filter_map(|id| PhpRelease::parse(&format!("{branch}.{}", id % 100))),
        );

        let checksum = announced_checksum(&response, latest).ok_or_else(|| {
            io::Error::other(format!(
                "php.net announces no sha256 for php-{latest}.tar.gz"
            ))
        })?;
        for (path, version) in &pins {
            if PhpRelease::parse(version).is_some_and(|pin| stale.contains(&pin))
                && let Some(old) = recipe_checksum(&fs::read_to_string(workspace.join(path))?)
            {
                raises.insert(old, checksum.clone());
            }
        }
        for release in stale {
            println!("{branch}: raising {release} to {latest}");
            raises.insert(release.to_string(), latest.to_string());
            raises.extend(version_ids(release).into_iter().zip(version_ids(latest)));
        }
    }
    Ok(raises)
}

/// The releases the floor, the pins and the CI matrices name.
fn named_releases(
    workspace: &Path,
    pins: &[(PathBuf, String)],
) -> io::Result<BTreeSet<PhpRelease>> {
    let mut named: BTreeSet<_> = pins
        .iter()
        .map(|(_, version)| version.as_str())
        .chain(PHP_SECURITY_FLOOR.map(|(_, floor)| floor))
        .filter_map(PhpRelease::parse)
        .collect();
    for workflow in PINNED_WORKFLOWS {
        let text = fs::read_to_string(workspace.join(workflow))?;
        named.extend(
            text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
                .filter_map(PhpRelease::parse),
        );
    }
    Ok(named)
}

/// `release`'s `PHP_VERSION_ID` as C and as Rust write it. The id of a branch's
/// first release also stands for the whole branch, so it has none to raise.
fn version_ids(release: PhpRelease) -> Vec<String> {
    let id = release.version_id();
    if id.is_multiple_of(100) {
        return Vec::new();
    }
    vec![id.to_string(), format!("{}_{:03}", id / 1000, id % 1000)]
}

/// `text` with every whole old value replaced. A line that names a fixture file
/// stays, as the file keeps its name.
fn raise(text: &str, raises: &BTreeMap<String, String>) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            if line.contains("fixtures/") {
                return line.to_string();
            }
            raises.iter().fold(line.to_string(), |line, (old, new)| {
                replace_whole(&line, old, new)
            })
        })
        .collect()
}

/// Replaces `old` where it stands alone: `8.5.1` is no part of `8.5.14`, nor
/// `8.6.0` of `8.6.0RC4`. Only a release may follow a letter, as in `php8.5.1`.
fn replace_whole(line: &str, old: &str, new: &str) -> String {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let is_release = old.contains('.');
    let mut replaced = String::with_capacity(line.len());
    let mut copied = 0;
    for (start, _) in line.match_indices(old) {
        let end = start + old.len();
        let continued = line[..start]
            .ends_with(|c: char| c.is_ascii_digit() || c == '.' || (!is_release && is_word(c)))
            || line[end..].starts_with(is_word);
        if !continued {
            replaced.push_str(&line[copied..start]);
            replaced.push_str(new);
            copied = end;
        }
    }
    replaced.push_str(&line[copied..]);
    replaced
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
fn latest_release(branch: &str, releases: Option<&Path>) -> DynResult<PhpRelease> {
    if let Some(release) = announced_release(&announcement(branch, releases)?, branch) {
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

/// php.net's response about `branch`, or the one the `releases` file holds.
fn announcement(branch: &str, releases: Option<&Path>) -> DynResult<String> {
    let Some(file) = releases else {
        return fetch(&format!("{RELEASES_URL}{branch}"));
    };
    let responses: serde_json::Value = serde_json::from_str(&fs::read_to_string(file)?)?;
    let response = responses.get(branch).ok_or_else(|| {
        io::Error::other(format!(
            "{} holds no response about PHP {branch}",
            file.display()
        ))
    })?;
    Ok(response.to_string())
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

/// The general release of `branch` that php.net's response names.
fn announced_release(json: &str, branch: &str) -> Option<PhpRelease> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    PhpRelease::parse(value.get("version")?.as_str()?)
        .filter(|release| release.branch() == branch && release.is_general_availability())
}

/// The sha256 php.net announces for `release`'s `.tar.gz`, the archive recipes name.
fn announced_checksum(json: &str, release: PhpRelease) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let archive = format!("php-{release}.tar.gz");
    let source = value
        .get("source")?
        .as_array()?
        .iter()
        .find(|source| source["filename"] == archive.as_str())?;
    let sha256 = source.get("sha256")?.as_str()?;
    let whole = sha256.len() == 64 && sha256.chars().all(|c| c.is_ascii_hexdigit());
    whole.then(|| sha256.to_string())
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

fn recipe_checksum(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let checksum = value.pointer("/source_overrides/php-src/sha256")?;
    Some(checksum.as_str()?.to_string())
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

    /// php.net's response about a branch whose newest release is `version`.
    fn response(version: &str, sha256: &str) -> String {
        format!(
            r#"{{"version":"{version}","source":[{{"filename":"php-{version}.tar.bz2","sha256":"0"}},{{"filename":"php-{version}.tar.gz","sha256":"{sha256}"}}]}}"#
        )
    }

    #[test]
    fn announced_release_reads_php_net_json() {
        assert_eq!(
            announced_release(
                r#"{"announcement":true,"version":"8.5.12","date":"22 Oct 2026"}"#,
                "8.5"
            ),
            Some(release("8.5.12"))
        );
        for unusable in [
            r#"{"error":"Unknown version"}"#,
            r#"{"version":"8.6.1"}"#,
            r#"{"version":"8.5.12RC1"}"#,
            "not json",
        ] {
            assert_eq!(announced_release(unusable, "8.5"), None, "{unusable}");
        }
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
            (PathBuf::from("b.yml"), "8.4.29".to_string()),
        ];
        assert!(branch_problems("8.5", floor, &pins).is_empty());

        let next_patch = floor.version_id() % 100 + 1;
        let problems = branch_problems("8.5", release(&format!("8.5.{next_patch}")), &pins);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("RIPHT_PHP_SECURITY_FLOOR_STALE"));
        assert!(problems[1].starts_with("RIPHT_PHP_PIN_STALE: a.yml"));
    }

    #[test]
    fn announced_checksum_is_the_gzip_archives() {
        let sum = "b".repeat(64);

        assert_eq!(
            announced_checksum(&response("8.5.3", &sum), release("8.5.3")),
            Some(sum.clone())
        );
        assert_eq!(
            announced_checksum(&response("8.5.3", &sum), release("8.5.4")),
            None
        );
        for malformed in ["", &sum[1..], &"z".repeat(64)] {
            assert_eq!(
                announced_checksum(&response("8.5.3", malformed), release("8.5.3")),
                None,
                "{malformed:?}"
            );
        }
    }

    #[test]
    fn only_whole_releases_are_raised() {
        let raises = BTreeMap::from([("8.5.2".to_string(), "8.5.3".to_string())]);
        let text = "php-8.5.2.tar.gz \"8.5.2\" php8.5.2-x86 8.5.20 18.5.2 1.8.5.2 8.5.2RC1\n\
                    include_str!(\"fixtures/php-8.5.2.json\")\n";

        assert_eq!(
            raise(text, &raises),
            "php-8.5.3.tar.gz \"8.5.3\" php8.5.3-x86 8.5.20 18.5.2 1.8.5.2 8.5.2RC1\n\
             include_str!(\"fixtures/php-8.5.2.json\")\n"
        );
    }

    #[test]
    fn only_whole_version_ids_are_raised() {
        let raises = BTreeMap::from([
            ("80502".to_string(), "80503".to_string()),
            ("80_502".to_string(), "80_503".to_string()),
        ]);

        assert_eq!(
            raise("80502 (80_502) f80502 X_80502 805021 80_502_1\n", &raises),
            "80503 (80_503) f80502 X_80502 805021 80_502_1\n"
        );
    }

    #[test]
    fn a_version_id_that_opens_a_branch_is_not_raised() {
        assert_eq!(version_ids(release("8.5.2")), ["80502", "80_502"]);
        assert!(version_ids(release("8.6.0")).is_empty());
    }

    /// PHP 8.5's floor plus `patches`.
    fn after_floor(patches: u32) -> PhpRelease {
        let floor = security_floor("8.5").unwrap();
        release(&format!("8.5.{}", floor.version_id() % 100 + patches))
    }

    /// A file of php.net's responses, where only PHP 8.5's differs from the floor.
    fn responses(root: &Path, php_8_5: &str) -> PathBuf {
        let responses = PHP_SECURITY_FLOOR.map(|(branch, floor)| match branch {
            "8.5" => format!(r#""8.5":{php_8_5}"#),
            _ => format!(r#""{branch}":{}"#, response(floor, &"a".repeat(64))),
        });
        let file = root.join("releases.json");
        fs::write(&file, format!("{{{}}}", responses.join(","))).unwrap();
        file
    }

    /// Every kind of file that names a release, and whether an update raises it.
    fn files(version: PhpRelease, sha256: &str) -> [(&'static str, String, bool); 10] {
        let recipe = format!(
            r#"{{"php_version":"{version}","source_overrides":{{"php-src":{{"location":"https://example.com/php-{version}.tar.gz","sha256":"{sha256}"}}}}}}"#
        );
        let craft = format!("php-version: \"{version}\"\n");
        let id = format!("id == {}\n", version.version_id());
        let named = format!("\"{version}\"\n");
        [
            (".github/workflows/ci.yml", named.clone(), true),
            (".github/workflows/release.yml", named.clone(), true),
            (".github/php-prefix/recipe.json", recipe.clone(), true),
            (".github/windows-php/craft.yml", craft, true),
            ("tests/version.rs", id, true),
            ("tests/fixtures/lock.json", recipe, false),
            ("CHANGELOG.md", named.clone(), false),
            ("docs/shipping.md", named.clone(), false),
            ("crates/ripht-cli/README.md", named.clone(), false),
            (
                "crates/ripht-runtime-manifest/src/build_selection.rs",
                named,
                false,
            ),
        ]
    }

    fn workspace(version: PhpRelease) -> tempfile::TempDir {
        let workspace = tempfile::tempdir().unwrap();
        for (path, text, _) in files(version, &"a".repeat(64)) {
            let path = workspace.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        for args in [["init", "--quiet"], ["add", "."]] {
            let git = Command::new("git")
                .current_dir(&workspace)
                .args(args)
                .status();
            assert!(git.unwrap().success(), "git {args:?}");
        }
        workspace
    }

    #[test]
    fn an_update_raises_every_pin_and_leaves_history_alone() {
        let (floor, next) = (after_floor(0), after_floor(1));
        let (old_sum, new_sum) = ("a".repeat(64), "b".repeat(64));
        let workspace = workspace(floor);
        let root = workspace.path();
        let releases = responses(root, &response(&next.to_string(), &new_sum));

        update(root, Some(&releases)).unwrap();

        let (before, after) = (files(floor, &old_sum), files(next, &new_sum));
        for ((path, old, raised), (_, new, _)) in before.iter().zip(&after) {
            assert_eq!(
                &fs::read_to_string(root.join(path)).unwrap(),
                if *raised { new } else { old },
                "{path}"
            );
        }

        let (ci, stale_matrix, _) = &before[0];
        fs::write(root.join(ci), stale_matrix).unwrap();
        update(root, Some(&releases)).unwrap();
        assert_eq!(fs::read_to_string(root.join(ci)).unwrap(), after[0].1);
    }

    #[test]
    fn a_release_the_raised_floor_refuses_is_raised_too() {
        let workspace = workspace(after_floor(0));
        let (skipped, latest) = (after_floor(1), after_floor(2));
        let releases = responses(
            workspace.path(),
            &response(&latest.to_string(), &"b".repeat(64)),
        );

        let raises = pending_raises(workspace.path(), Some(&releases)).unwrap();

        assert_eq!(raises[&skipped.to_string()], latest.to_string());
        assert!(!raises.contains_key(&latest.to_string()));
    }

    #[test]
    fn an_update_refuses_a_response_it_cannot_use() {
        let workspace = workspace(after_floor(0));
        for unusable in [
            r#"{"error":"Unknown version"}"#.to_string(),
            response(&after_floor(1).to_string(), ""),
        ] {
            let releases = responses(workspace.path(), &unusable);
            let error = update(workspace.path(), Some(&releases)).unwrap_err();
            assert!(error.to_string().contains("8.5"), "{unusable}: {error}");
        }

        let recipe = workspace.path().join(".github/php-prefix/recipe.json");
        let kept = recipe_pin(&fs::read_to_string(recipe).unwrap());
        assert_eq!(kept, Some(after_floor(0).to_string()));
    }
}
