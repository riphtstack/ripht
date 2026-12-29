//! Wiring a Cargo workspace's `.cargo/config.toml` to the project's
//! `ripht.toml` when running `ripht use`.
//!
//! Writes `[env] RIPHT_PHP_PROJECT = { value = "<relative path>", relative = true }`
//! so Cargo's build scripts pick the same PHP build as `ripht run` and
//! `ripht serve`. On Windows, also ensures
//! `[target.x86_64-pc-windows-msvc] rustflags` enables
//! `-C target-feature=+crt-static` to match Ripht's statically linked PHP
//! prefix, and detects conflicting `build.rustflags` or string-formatted
//! target rustflags in ancestor Cargo configs.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use toml_edit::{Document, Item, Table, Value};

use super::edit::{add_entry, last_end, set_value};
use super::{lock_project, project_target, settings_text, write_settings};
use crate::problem::toml_reason;

const PROJECT_ENV: &str = "RIPHT_PHP_PROJECT";
/// Cargo's target for Windows, whose PHP build links the static C runtime.
const WINDOWS_TARGET: &str = "x86_64-pc-windows-msvc";
const CRT_STATIC: &str = "target-feature=+crt-static";

pub(crate) fn workspace(file: &Path) -> io::Result<Option<PathBuf>> {
    let Some(manifest) = file
        .ancestors()
        .skip(1)
        .map(|directory| directory.join("Cargo.toml"))
        .find(|path| path.is_file())
    else {
        return Ok(None);
    };
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let result = Command::new(cargo)
        .args([
            "locate-project",
            "--workspace",
            "--message-format",
            "plain",
            "--offline",
            "--manifest-path",
        ])
        .arg(&manifest)
        .output()
        .map_err(|error| io::Error::other(format!("Cannot locate the Cargo workspace: {error}")))?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "Cannot locate the Cargo workspace: [cargo] {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    let workspace_manifest = reported_path(result.stdout.trim_ascii_end())?;
    let workspace = workspace_manifest
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            io::Error::other("Cargo did not report an absolute workspace manifest path")
        })?;
    Ok(Some(workspace.to_path_buf()))
}

#[cfg(unix)]
fn reported_path(bytes: &[u8]) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(windows)]
fn reported_path(bytes: &[u8]) -> io::Result<PathBuf> {
    String::from_utf8(bytes.to_vec())
        .map(PathBuf::from)
        .map_err(|_| io::Error::other("Cargo reported a workspace path that is not UTF-8"))
}

/// Points the workspace's Cargo settings at `file`.
#[cfg(unix)]
pub(crate) fn reference(file: &Path) -> io::Result<()> {
    match workspace(file)? {
        Some(workspace) => reference_in(file, &workspace),
        None => Ok(()),
    }
}

/// Points the Cargo settings of `workspace` at `file`. On Windows they also make
/// Cargo link the static C runtime the PHP build was compiled against.
pub(crate) fn reference_in(file: &Path, workspace: &Path) -> io::Result<()> {
    let path = config_path(workspace)?;
    write_reference(&path, file, workspace).map_err(|error| in_settings(&path, &error))
}

/// `error` with the Cargo settings file `path` that it is about.
fn in_settings(path: &Path, error: &impl fmt::Display) -> io::Error {
    io::Error::other(format!(
        "'{}': {}",
        dunce::simplified(path).display(),
        toml_reason(error)
    ))
}

fn write_reference(path: &Path, file: &Path, workspace: &Path) -> io::Result<()> {
    fs::create_dir_all(path.parent().expect("the settings sit in .cargo"))?;
    let target = project_target(path)?;
    let lock = lock_project(&target, true)?;
    let (text, permissions) = settings_text(&target)?;
    let mut edited = with_project_env(&text, file, workspace)?;
    if cfg!(windows) {
        edited = with_crt_static(&edited)?;
    }
    if edited != text {
        write_settings(&target, &edited, permissions, &lock)?;
    }
    Ok(())
}

/// The workspace's Cargo settings file: `.cargo/config` when it exists, as Cargo
/// reads it first, otherwise `.cargo/config.toml`.
fn config_path(workspace: &Path) -> io::Result<PathBuf> {
    let cargo_dir = workspace.join(".cargo");
    let legacy = cargo_dir.join("config");
    Ok(if legacy.try_exists()? {
        legacy
    } else {
        cargo_dir.join("config.toml")
    })
}

/// The settings `text` with `RIPHT_PHP_PROJECT` naming `file`, relative to the
/// workspace.
fn with_project_env(text: &str, file: &Path, workspace: &Path) -> io::Result<String> {
    let file = dunce::simplified(file);
    let reference = file
        .strip_prefix(dunce::simplified(workspace))
        .unwrap_or(file);
    let reference = reference
        .to_str()
        .ok_or_else(|| io::Error::other("The Ripht project path must be UTF-8 for Cargo"))?;
    // Forward slashes keep a committed config working on every platform.
    let reference = if cfg!(windows) {
        reference.replace('\\', "/")
    } else {
        reference.to_owned()
    };
    let config = Document::parse(text).map_err(io::Error::other)?;
    if let Some(existing) = config.get("env").and_then(|env| env.get(PROJECT_ENV)) {
        if existing.get("value").and_then(Item::as_str) == Some(reference.as_str())
            && existing.get("relative").and_then(Item::as_bool) == Some(true)
        {
            return Ok(text.to_owned());
        }
        return Err(io::Error::other(format!(
            "{PROJECT_ENV} is already set. This Cargo workspace can use only one Ripht project file."
        )));
    }

    let reference = Value::from(reference);
    let selection = format!("{{ value = {reference}, relative = true }}");
    set_value(text, &["env"], PROJECT_ENV, &selection)
}

/// The settings `text` with `-C target-feature=+crt-static` after the Windows
/// target's other rustflags. A flag that turns `crt-static` off is refused.
fn with_crt_static(text: &str) -> io::Result<String> {
    let config = Document::parse(text).map_err(io::Error::other)?;
    let written = windows_rustflags(&config);
    let flags: Vec<String> = match written {
        None => Vec::new(),
        Some(item) => {
            if let Some(text) = item.as_str() {
                text.split_whitespace().map(str::to_owned).collect()
            } else if let Some(array) = item.as_array() {
                array
                    .iter()
                    .map(|flag| flag.as_str().map(str::to_owned))
                    .collect::<Option<_>>()
                    .ok_or_else(rustflags_invalid)?
            } else {
                return Err(rustflags_invalid());
            }
        }
    };
    let features = target_features(&flags);
    if features.contains(&"-crt-static") {
        return Err(io::Error::other(format!(
            "[target.{WINDOWS_TARGET}] rustflags turn crt-static off, and Ripht's Windows PHP build needs it on. Remove -crt-static."
        )));
    }
    if features.contains(&"+crt-static") {
        return Ok(text.to_owned());
    }

    let added = format!(r#""-C", "{CRT_STATIC}""#);
    if let Some(array) = written.and_then(Item::as_array) {
        let last = last_end(array.iter().map(Value::span));
        return Ok(add_entry(text, array.span(), last, &added));
    }
    let flags = match written.and_then(Item::as_str) {
        Some(flags) => Value::from(format!("{} -C {CRT_STATIC}", flags.trim_end())).to_string(),
        None => format!("[{added}]"),
    };
    set_value(text, &["target", WINDOWS_TARGET], "rustflags", &flags)
}

fn rustflags_invalid() -> io::Error {
    io::Error::other(format!(
        "Cargo [target.{WINDOWS_TARGET}] rustflags must be a string or a list of strings"
    ))
}

/// Every target feature the flags set, as written: `+crt-static`, `-crt-static`.
fn target_features(flags: &[String]) -> Vec<&str> {
    let mut features = Vec::new();
    let mut codegen = false;
    for flag in flags {
        let option = if codegen {
            codegen = false;
            Some(flag.as_str())
        } else if flag == "-C" || flag == "--codegen" {
            codegen = true;
            None
        } else {
            flag.strip_prefix("--codegen=")
                .or_else(|| flag.strip_prefix("-C"))
        };
        if let Some(list) = option.and_then(|option| option.strip_prefix("target-feature=")) {
            features.extend(list.split(',').map(str::trim));
        }
    }
    features
}

/// Why adding crt-static to the Windows target's rustflags in `workspace` would
/// change what Cargo builds with, when it would. Cargo reads `.cargo/config.toml`
/// from `directory` and each one above it, then from `cargo_home`, and takes
/// rustflags from the first source set: target rustflags, joined across files,
/// before `build.rustflags`. So the first target rustflags would silently drop a
/// `build.rustflags`, and a string written in another file cannot join the list
/// written here.
#[cfg(any(windows, test))]
pub(crate) fn crt_static_conflict(
    workspace: &Path,
    directory: &Path,
    cargo_home: Option<&Path>,
) -> io::Result<Option<String>> {
    let own = config_path(workspace)?;
    let (text, _) = settings_text(&own).map_err(|error| in_settings(&own, &error))?;
    if with_crt_static(&text).map_err(|error| in_settings(&own, &error))? == text {
        return Ok(None);
    }
    let original = Document::parse(text).map_err(|error| in_settings(&own, &error))?;
    let mut build =
        std::env::var_os("CARGO_BUILD_RUSTFLAGS").map(|_| "CARGO_BUILD_RUSTFLAGS".to_owned());
    let mut targeted = has_target_rustflags(&original);
    let mut seen = std::collections::BTreeSet::from([own.clone()]);
    let directories = directory
        .ancestors()
        .chain(workspace.ancestors())
        .map(|directory| directory.join(".cargo"))
        .chain(cargo_home.map(Path::to_path_buf));
    for directory in directories {
        for name in ["config", "config.toml"] {
            let path = directory.join(name);
            if !seen.insert(path.clone()) {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(in_settings(&path, &error)),
            };
            let config = Document::parse(text).map_err(|error| in_settings(&path, &error))?;
            if windows_rustflags(&config).is_some_and(Item::is_str) {
                return Ok(Some(format!(
                    "{} sets [target.{WINDOWS_TARGET}] rustflags as a string, which Cargo cannot merge with `ripht use`. Write them as an array instead.",
                    path.display()
                )));
            }
            targeted |= has_target_rustflags(&config);
            if build.is_none()
                && config
                    .get("build")
                    .and_then(Item::as_table_like)
                    .is_some_and(|build| build.contains_key("rustflags"))
            {
                build = Some(format!("build.rustflags in {}", path.display()));
            }
        }
    }
    Ok(build.filter(|_| !targeted).map(|build| {
        format!(
            "{build} would stop applying once this workspace sets the Windows target's rustflags, which Ripht's PHP build needs for -C target-feature=+crt-static. Move those flags to [target.{WINDOWS_TARGET}] rustflags, then run ripht use again."
        )
    }))
}

fn windows_rustflags(config: &Table) -> Option<&Item> {
    config.get("target")?.get(WINDOWS_TARGET)?.get("rustflags")
}

/// Whether the settings give the Windows target rustflags, directly or through a
/// `cfg(..)` target.
#[cfg(any(windows, test))]
fn has_target_rustflags(config: &Table) -> bool {
    config
        .get("target")
        .and_then(Item::as_table_like)
        .is_some_and(|targets| {
            targets.iter().any(|(name, target)| {
                (name == WINDOWS_TARGET || name.starts_with("cfg("))
                    && target
                        .as_table_like()
                        .is_some_and(|target| target.contains_key("rustflags"))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crt_static_is_added_to_a_config_without_rustflags() {
        assert_eq!(
            with_crt_static("").unwrap(),
            "[target.x86_64-pc-windows-msvc]\nrustflags = [\"-C\", \"target-feature=+crt-static\"]\n"
        );
    }

    #[test]
    fn crt_static_joins_the_flags_already_set() {
        let listed = with_crt_static(
            "[target.x86_64-pc-windows-msvc]\nrustflags = [\"-C\", \"target-cpu=native\"]\n",
        )
        .unwrap();
        let spaced = with_crt_static(
            "[target.x86_64-pc-windows-msvc]\nrustflags = \"-C target-cpu=native\"\n",
        )
        .unwrap();

        assert!(
            listed.contains(
                "[\"-C\", \"target-cpu=native\", \"-C\", \"target-feature=+crt-static\"]"
            )
        );
        assert!(spaced.contains("\"-C target-cpu=native -C target-feature=+crt-static\""));
    }

    #[test]
    fn crt_static_keeps_the_text_around_it() {
        let table = "[target.x86_64-pc-windows-msvc]\r\n";
        let listed = with_crt_static(&format!(
            "{table}rustflags = [\r\n  \"-C\", \"target-cpu=native\", # ours\r\n]\r\n"
        ))
        .unwrap();
        let missing = with_crt_static(&format!("{table}linker = \"lld\" # ours\r\n")).unwrap();

        assert_eq!(
            listed,
            format!(
                "{table}rustflags = [\r\n  \"-C\", \"target-cpu=native\", \"-C\", \"target-feature=+crt-static\", # ours\r\n]\r\n"
            )
        );
        assert_eq!(
            missing,
            format!(
                "{table}linker = \"lld\" # ours\r\nrustflags = [\"-C\", \"target-feature=+crt-static\"]\r\n"
            )
        );
    }

    #[test]
    fn crt_static_already_on_is_left_alone() {
        for config in [
            "[target.x86_64-pc-windows-msvc]\nrustflags = [\"-C\", \"target-feature=+crt-static\"]\n",
            "[target.x86_64-pc-windows-msvc]\nrustflags = [\"-Ctarget-feature=+avx2,+crt-static\"]\n",
            "[target.x86_64-pc-windows-msvc]\nrustflags = \"--codegen target-feature=+crt-static\"\n",
        ] {
            assert_eq!(with_crt_static(config).unwrap(), config);
        }
    }

    #[test]
    fn crt_static_turned_off_is_refused() {
        let error = with_crt_static(
            "[target.x86_64-pc-windows-msvc]\nrustflags = [\"-C\", \"target-feature=-crt-static\"]\n",
        )
        .unwrap_err();

        assert!(error.to_string().contains("Remove -crt-static"), "{error}");
    }

    #[test]
    fn the_project_reference_is_relative_to_the_workspace() {
        let workspace = Path::new("/work/app");

        let config = with_project_env("", &workspace.join("ripht.toml"), workspace).unwrap();

        assert_eq!(
            config,
            "[env]\nRIPHT_PHP_PROJECT = { value = \"ripht.toml\", relative = true }\n"
        );
    }

    #[test]
    fn connecting_cargo_keeps_the_rest_of_its_settings() {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join(".cargo/config.toml");
        let written = "# flags\r\n[target.x86_64-pc-windows-msvc]\r\nrustflags = [\"-C\", \"target-feature=+crt-static\"] # PHP\r\n# last";
        fs::create_dir(root.path().join(".cargo")).unwrap();
        fs::write(&settings, written).unwrap();

        reference_in(&root.path().join("ripht.toml"), root.path()).unwrap();

        assert_eq!(
            fs::read_to_string(&settings).unwrap(),
            format!(
                "{written}\r\n\r\n[env]\r\nRIPHT_PHP_PROJECT = {{ value = \"ripht.toml\", relative = true }}\r\n"
            )
        );
    }

    fn conflict(parent: &str, own: Option<&str>) -> Option<String> {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("app");
        fs::create_dir_all(root.path().join(".cargo")).unwrap();
        fs::create_dir_all(workspace.join(".cargo")).unwrap();
        fs::write(root.path().join(".cargo/config.toml"), parent).unwrap();
        if let Some(own) = own {
            fs::write(workspace.join(".cargo/config.toml"), own).unwrap();
        }
        crt_static_conflict(&workspace, &workspace, None).unwrap()
    }

    #[test]
    fn build_rustflags_the_first_target_rustflags_would_drop_is_named() {
        let found = conflict(
            "[build]\nrustflags = [\"-C\", \"target-cpu=native\"]\n",
            None,
        )
        .unwrap();

        assert!(found.starts_with("build.rustflags in "), "{found}");
        assert!(found.contains("config.toml would stop applying"), "{found}");
    }

    #[test]
    fn build_rustflags_already_overridden_by_target_rustflags_is_no_conflict() {
        let parent = "[build]\nrustflags = [\"-C\", \"target-cpu=native\"]\n[target.'cfg(windows)']\nrustflags = [\"-C\", \"link-arg=/STACK:8000000\"]\n";

        assert_eq!(conflict(parent, None), None);
    }

    #[test]
    fn crt_static_already_on_is_no_conflict() {
        let own = "[target.x86_64-pc-windows-msvc]\nrustflags = [\"-C\", \"target-feature=+crt-static\"]\n";

        assert_eq!(conflict("[build]\nrustflags = [\"-g\"]\n", Some(own)), None);
    }

    #[test]
    fn string_rustflags_in_another_file_are_named() {
        let parent = "[target.x86_64-pc-windows-msvc]\nrustflags = \"-C target-cpu=native\"\n";

        assert!(conflict(parent, None).unwrap().contains("as a string"));
    }

    #[test]
    fn a_member_reference_uses_forward_slashes() {
        let workspace = Path::new("/work");

        let config = with_project_env(
            "",
            &workspace.join("crates").join("app").join("ripht.toml"),
            workspace,
        )
        .unwrap();

        assert_eq!(
            config,
            "[env]\nRIPHT_PHP_PROJECT = { value = \"crates/app/ripht.toml\", relative = true }\n"
        );
    }
}
