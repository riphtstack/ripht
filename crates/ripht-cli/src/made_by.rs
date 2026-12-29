//! Recognizing a PHP build that another Ripht made.
//!
//! Every `ripht` executable keeps its version in a section of its own. A
//! stored build's executable is a `ripht`, so its version is read from the
//! file and nothing has to start it. An executable without the section comes
//! from a Ripht that did not write one yet.

use std::cmp::Ordering;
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

/// The Ripht that made a PHP build, compared with this one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MadeBy {
    Same,
    Older { php_version: String },
    Newer { php_version: String },
}

impl MadeBy {
    /// Reads which Ripht made the build at `build`.
    pub(crate) fn read(build: &Path) -> Result<Self, PhpBuildError> {
        match PhpBuild::ensure_link_plan_schema(build) {
            Err(PhpBuildError::UnsupportedLinkPlanSchema {
                php_version, found, ..
            }) => {
                return Ok(Self::new(found.cmp(&LINK_PLAN_SCHEMA_VERSION), php_version));
            }
            result => result?,
        }
        let path = build.join("ripht-runtime.json");
        let profile =
            fs::read_to_string(&path).map_err(|source| PhpBuildError::Io { path, source })?;
        let profile = RuntimeProfile::from_json(&profile).map_err(PhpBuildError::Metadata)?;
        let worker = build.join(profile.artifacts().worker().as_str());

        Ok(Self::new(
            version_order(&worker),
            profile.php_version().to_owned(),
        ))
    }

    fn new(order: Ordering, php_version: String) -> Self {
        match order {
            Ordering::Less => Self::Older { php_version },
            Ordering::Equal => Self::Same,
            Ordering::Greater => Self::Newer { php_version },
        }
    }
}

/// The branch `ripht use` takes for `php_version`: `8.5` for `8.5.14`.
pub(crate) fn php_branch(php_version: &str) -> String {
    PhpRelease::parse(php_version)
        .map_or_else(|| php_version.to_owned(), |release| release.branch())
}

/// Compares the Ripht version of `executable` with this one. A file that is not
/// an executable is no Ripht at all, and starting it reports why.
fn version_order(executable: &Path) -> Ordering {
    let Ok(file) = File::open(executable) else {
        return Ordering::Equal;
    };
    let contents = ReadCache::new(file);
    let Ok(executable) = object::File::parse(&contents) else {
        return Ordering::Equal;
    };
    let version = executable
        .section_by_name(VERSION_SECTION)
        .and_then(|section| section.data().ok())
        .unwrap_or_default();

    // Read through `black_box`, or the linker drops the section as unused.
    precedence(version).cmp(&precedence(black_box(&STORED_VERSION)))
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
    fn this_executable_has_this_version() {
        let executable = std::env::current_exe().unwrap();

        assert_eq!(version_order(&executable), Ordering::Equal);
    }
}
