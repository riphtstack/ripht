//! Recognizing a PHP build that an older Ripht made.
//!
//! Every `ripht` executable keeps its version in a section of its own. A
//! stored build's executable is a `ripht`, so its version is read from the
//! file and nothing has to start it. An executable without the section comes
//! from a Ripht that did not write one yet.

use std::fs::{self, File};
use std::hint::black_box;
use std::path::Path;

use object::{Object, ObjectSection, ReadCache};
use ripht::advanced::build::{LINK_PLAN_SCHEMA_VERSION, PhpRelease};
use ripht::runtime::RuntimeProfile;
use ripht::{PhpBuild, PhpBuildError};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `object` looks up `.ripht` as `__ripht` in a macOS executable.
const VERSION_SECTION: &str = ".ripht";

#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__TEXT,__ripht"))]
#[cfg_attr(not(target_os = "macos"), unsafe(link_section = ".ripht"))]
static STORED_VERSION: [u8; VERSION.len()] = match VERSION.as_bytes().first_chunk() {
    Some(version) => *version,
    None => unreachable!(),
};

/// The PHP version of the build at `build`, when an older Ripht made it.
///
/// Fails like [`PhpBuild::ensure_link_plan_schema`] for a build a newer Ripht
/// made.
pub(crate) fn older_php_version(build: &Path) -> Result<Option<String>, PhpBuildError> {
    match PhpBuild::ensure_link_plan_schema(build) {
        Err(PhpBuildError::UnsupportedLinkPlanSchema {
            php_version, found, ..
        }) if found < LINK_PLAN_SCHEMA_VERSION => return Ok(Some(php_version)),
        result => result?,
    }
    let path = build.join("ripht-runtime.json");
    let profile = fs::read_to_string(&path).map_err(|source| PhpBuildError::Io { path, source })?;
    let profile = RuntimeProfile::from_json(&profile).map_err(PhpBuildError::Metadata)?;
    let worker = build.join(profile.artifacts().worker().as_str());

    Ok(is_older(&worker).then(|| profile.php_version().to_owned()))
}

/// The branch `ripht use` takes for `php_version`: `8.5` for `8.5.14`.
pub(crate) fn php_branch(php_version: &str) -> String {
    PhpRelease::parse(php_version)
        .map_or_else(|| php_version.to_owned(), |release| release.branch())
}

/// Whether an older Ripht made `executable`. A file that is not an executable
/// is no Ripht at all, and starting it reports why.
fn is_older(executable: &Path) -> bool {
    let Ok(file) = File::open(executable) else {
        return false;
    };
    let contents = ReadCache::new(file);
    let Ok(executable) = object::File::parse(&contents) else {
        return false;
    };
    let version = executable
        .section_by_name(VERSION_SECTION)
        .and_then(|section| section.data().ok())
        .unwrap_or_default();

    // Read through `black_box`, or the linker drops the section as unused.
    precedence(version) < precedence(black_box(&STORED_VERSION))
}

/// Orders versions as Cargo does. Anything that is not a version comes first.
fn precedence(version: &[u8]) -> impl Ord {
    let version = str::from_utf8(version).ok()?.trim_end_matches('\0');
    let (release, prerelease) = version.split_once('-').unwrap_or((version, ""));
    let release = release
        .split('.')
        .map(|number| number.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let identifiers = prerelease
        .split('.')
        .map(|identifier| identifier.parse::<u64>().map_err(|_| identifier))
        .collect::<Vec<_>>();

    Some((release, prerelease.is_empty(), identifiers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_as_cargo_orders_them() {
        let ordered = [
            "",
            "0.4.0-alpha.20",
            "0.4.0-beta.9",
            "0.4.0-beta.13",
            "0.4.0",
            "0.4.1-beta.1",
            "0.10.0",
        ];

        assert!(ordered.is_sorted_by(|left, right| {
            precedence(left.as_bytes()) < precedence(right.as_bytes())
        }));
    }

    #[test]
    fn this_executable_is_not_older() {
        let executable = std::env::current_exe().unwrap();

        assert!(!is_older(&executable));
    }
}
