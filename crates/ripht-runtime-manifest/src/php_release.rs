use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::build_contract::{PHP_VERSION_HEADER, php_include_dir, php_version_id};

/// The first release of each supported PHP branch that carries every
/// published security fix.
///
/// A prefix, recipe, or artifact below its branch's entry is refused. Raise an
/// entry the day its branch ships a newer release.
pub const PHP_SECURITY_FLOOR: [(&str, &str); 3] =
    [("8.4", "8.4.27"), ("8.5", "8.5.12"), ("8.6", "8.6.0RC4")];
/// The lowest `PHP_VERSION_ID` whose layouts this workspace mirrors.
pub const PHP_MIN_VERSION_ID: u32 = 80_400;
/// The first `PHP_VERSION_ID` past the supported branches.
pub const PHP_VERSION_ID_CEILING: u32 = 80_700;

/// A PHP release number, ordered the way php-src orders its tags.
///
/// `8.6.0alpha1 < 8.6.0beta3 < 8.6.0RC4 < 8.6.0 < 8.6.1`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PhpRelease {
    major: u32,
    minor: u32,
    patch: u32,
    stage: Stage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
enum Stage {
    Alpha(u32),
    Beta(u32),
    ReleaseCandidate(u32),
    General,
}

impl PhpRelease {
    /// Parses a php-src release such as `8.5.12`, `8.6.0beta3` or `8.6.0RC4`.
    ///
    /// Development builds (`8.6.0-dev`) and other suffixes are not releases.
    pub fn parse(version: &str) -> Option<Self> {
        let mut parts = version.splitn(3, '.');
        let major = number(parts.next()?)?;
        let minor = number(parts.next()?)?;
        let rest = parts.next()?;
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let patch = number(&rest[..digits])?;
        let stage = match &rest[digits..] {
            "" => Stage::General,
            suffix => {
                let (kind, serial) = ["alpha", "beta", "RC"]
                    .into_iter()
                    .find_map(|kind| Some((kind, suffix.strip_prefix(kind)?)))?;
                let serial = number(serial).filter(|serial| *serial != 0)?;
                match kind {
                    "alpha" => Stage::Alpha(serial),
                    "beta" => Stage::Beta(serial),
                    _ => Stage::ReleaseCandidate(serial),
                }
            }
        };
        Some(Self {
            major,
            minor,
            patch,
            stage,
        })
    }

    /// The release's branch, such as `8.5`.
    pub fn branch(&self) -> String {
        format!("{}.{}", self.major, self.minor)
    }

    /// The `PHP_VERSION_ID` php-src derives for this release.
    pub fn version_id(&self) -> u32 {
        self.major * 10_000 + self.minor * 100 + self.patch
    }

    /// Whether this is a general-availability release rather than a pre-release.
    pub fn is_general_availability(&self) -> bool {
        self.stage == Stage::General
    }
}

/// A decimal release component: ASCII digits, no sign, no leading zero.
fn number(text: &str) -> Option<u32> {
    let canonical = !text.is_empty()
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    canonical.then(|| text.parse().ok()).flatten()
}

impl Ord for PhpRelease {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch, self.stage).cmp(&(
            other.major,
            other.minor,
            other.patch,
            other.stage,
        ))
    }
}

impl PartialOrd for PhpRelease {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for PhpRelease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)?;
        match self.stage {
            Stage::Alpha(n) => write!(formatter, "alpha{n}"),
            Stage::Beta(n) => write!(formatter, "beta{n}"),
            Stage::ReleaseCandidate(n) => write!(formatter, "RC{n}"),
            Stage::General => Ok(()),
        }
    }
}

/// Why a PHP release may not be built, linked, or shipped.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PhpReleaseError {
    /// The version string is not a php-src release number.
    Unparsable(String),
    /// The release belongs to a branch outside 8.4 through 8.6.
    UnsupportedBranch(PhpRelease),
    /// The release predates its branch's [`PHP_SECURITY_FLOOR`] entry.
    BelowSecurityFloor {
        /// The refused release.
        release: PhpRelease,
        /// The first acceptable release of its branch.
        floor: PhpRelease,
    },
}

impl fmt::Display for PhpReleaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unparsable(version) => write!(
                formatter,
                "RIPHT_PHP_VERSION_UNREADABLE: {version:?} is not a PHP release number"
            ),
            Self::UnsupportedBranch(release) => write!(
                formatter,
                "RIPHT_PHP_VERSION_OUT_OF_RANGE: PHP {release} is outside the supported \
                 branches {}",
                supported_branches()
            ),
            Self::BelowSecurityFloor { release, floor } => write!(
                formatter,
                "RIPHT_PHP_SECURITY_FLOOR: PHP {release} is below the patched floor {floor}; \
                 build {floor} or newer"
            ),
        }
    }
}

impl std::error::Error for PhpReleaseError {}

fn supported_branches() -> String {
    PHP_SECURITY_FLOOR
        .iter()
        .map(|(branch, _)| *branch)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The first acceptable release of `branch`, or `None` for an unsupported branch.
pub fn security_floor(branch: &str) -> Option<PhpRelease> {
    PHP_SECURITY_FLOOR
        .iter()
        .find(|(candidate, _)| *candidate == branch)
        .and_then(|(_, floor)| PhpRelease::parse(floor))
}

/// Accepts `version` only when its branch is supported and it carries every
/// published security fix.
pub fn check_php_release(version: &str) -> Result<PhpRelease, PhpReleaseError> {
    let release =
        PhpRelease::parse(version).ok_or_else(|| PhpReleaseError::Unparsable(version.into()))?;
    let floor =
        security_floor(&release.branch()).ok_or(PhpReleaseError::UnsupportedBranch(release))?;
    if release < floor {
        return Err(PhpReleaseError::BelowSecurityFloor { release, floor });
    }
    Ok(release)
}

/// Returns the `PHP_VERSION` string declared by the prefix's `main/php_version.h`.
pub fn php_version(prefix: &Path) -> Option<String> {
    let text = fs::read_to_string(php_include_dir(prefix)?.join(PHP_VERSION_HEADER)).ok()?;
    text.lines().find_map(|line| {
        line.strip_prefix("#define PHP_VERSION \"")?
            .strip_suffix('"')
            .map(str::to_string)
    })
}

/// Why a prefix's PHP may not be linked.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PrefixReleaseError {
    /// The prefix declares no readable `PHP_VERSION`.
    VersionUnreadable(PathBuf),
    /// The declared release is refused.
    Release(PhpReleaseError),
    /// The prefix was configured thread-safe.
    ThreadSafe(PathBuf),
    /// `PHP_VERSION_ID`, which selects the mirrored layouts, names another
    /// release than `PHP_VERSION`.
    VersionIdMismatch {
        /// The declared `PHP_VERSION`.
        release: PhpRelease,
        /// The declared `PHP_VERSION_ID`, if any.
        version_id: Option<u32>,
    },
}

impl fmt::Display for PrefixReleaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VersionUnreadable(prefix) => write!(
                formatter,
                "RIPHT_PHP_VERSION_UNREADABLE: {} declares no PHP_VERSION in include/php/{PHP_VERSION_HEADER}",
                prefix.display()
            ),
            Self::Release(error) => error.fmt(formatter),
            Self::ThreadSafe(header) => write!(
                formatter,
                "RIPHT_PHP_ZTS_UNSUPPORTED: {} defines ZTS; the engine requires a non-thread-safe PHP build",
                header.display()
            ),
            Self::VersionIdMismatch {
                release,
                version_id,
            } => write!(
                formatter,
                "RIPHT_PHP_VERSION_ID_MISMATCH: PHP_VERSION {release} requires PHP_VERSION_ID {}, \
                 found {version_id:?}",
                release.version_id()
            ),
        }
    }
}

impl std::error::Error for PrefixReleaseError {}

/// Accepts a prefix whose PHP is a supported, patched, non-thread-safe release.
pub fn check_prefix_release(
    prefix: &Path,
    config_headers: &[&str],
) -> Result<PhpRelease, PrefixReleaseError> {
    let version = php_version(prefix)
        .ok_or_else(|| PrefixReleaseError::VersionUnreadable(prefix.to_path_buf()))?;
    let release = check_php_release(&version).map_err(PrefixReleaseError::Release)?;
    let version_id = php_version_id(prefix);
    if version_id != Some(release.version_id()) {
        return Err(PrefixReleaseError::VersionIdMismatch {
            release,
            version_id,
        });
    }
    if let Some(include_dir) = php_include_dir(prefix) {
        for header in config_headers {
            let path = include_dir.join(header);
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if text.lines().any(defines_zts) {
                return Err(PrefixReleaseError::ThreadSafe(path));
            }
        }
    }
    Ok(release)
}

/// Whether a preprocessor line defines `ZTS`, however the directive is spaced.
fn defines_zts(line: &str) -> bool {
    line.trim_start()
        .strip_prefix('#')
        .map(str::trim_start)
        .and_then(|directive| directive.strip_prefix("define"))
        .is_some_and(|rest| {
            rest.starts_with(char::is_whitespace) && rest.split_whitespace().next() == Some("ZTS")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> PhpRelease {
        PhpRelease::parse(version).expect(version)
    }

    #[test]
    fn pre_releases_order_before_their_general_release() {
        let ordered = [
            "8.6.0alpha1",
            "8.6.0alpha3",
            "8.6.0beta1",
            "8.6.0beta3",
            "8.6.0RC1",
            "8.6.0RC4",
            "8.6.0RC10",
            "8.6.0",
            "8.6.1",
            "8.7.0alpha1",
        ];
        for pair in ordered.windows(2) {
            assert!(
                release(pair[0]) < release(pair[1]),
                "{} < {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn non_release_strings_do_not_parse() {
        for version in [
            "8.6.0-dev",
            "8.6",
            "8.6.0rc4",
            "8.6.0RC",
            "8.6.0RC4a",
            "x.5.1",
            "",
            "+8.5.12",
            "8.05.12",
            "08.5.12",
            "8.4.0027",
            "8.6.0RC04",
            "8.6.0RC0",
            "8.5.+12",
        ] {
            assert_eq!(PhpRelease::parse(version), None, "{version}");
        }
    }

    #[test]
    fn display_round_trips() {
        for version in ["8.4.27", "8.6.0beta3", "8.6.0RC4", "8.6.0alpha2"] {
            assert_eq!(release(version).to_string(), version);
        }
    }

    #[test]
    fn version_id_matches_php_src() {
        assert_eq!(release("8.5.12").version_id(), 80_512);
        assert_eq!(release("8.6.0RC4").version_id(), 80_600);
        assert!(release("8.6.0").is_general_availability());
        assert!(!release("8.6.0RC4").is_general_availability());
    }

    #[test]
    fn the_floor_admits_only_patched_releases() {
        for accepted in [
            "8.4.27", "8.4.30", "8.5.12", "8.5.13", "8.6.0RC4", "8.6.0RC5", "8.6.0", "8.6.2",
        ] {
            assert_eq!(
                check_php_release(accepted).map(|r| r.to_string()),
                Ok(accepted.into())
            );
        }
        for (refused, floor) in [
            ("8.4.26", "8.4.27"),
            ("8.5.10", "8.5.12"),
            ("8.5.11", "8.5.12"),
            ("8.6.0beta3", "8.6.0RC4"),
            ("8.6.0RC3", "8.6.0RC4"),
        ] {
            assert_eq!(
                check_php_release(refused),
                Err(PhpReleaseError::BelowSecurityFloor {
                    release: release(refused),
                    floor: release(floor),
                }),
                "{refused}"
            );
        }
    }

    #[test]
    fn branches_outside_the_window_are_refused() {
        for version in ["8.3.36", "8.2.35", "8.7.0alpha1", "9.0.0"] {
            assert_eq!(
                check_php_release(version),
                Err(PhpReleaseError::UnsupportedBranch(release(version))),
                "{version}"
            );
        }
        assert!(matches!(
            check_php_release("8.5"),
            Err(PhpReleaseError::Unparsable(_))
        ));
    }

    #[test]
    fn every_floor_entry_lies_inside_the_version_window() {
        for (branch, floor) in PHP_SECURITY_FLOOR {
            let floor = release(floor);
            assert_eq!(floor.branch(), branch);
            assert!((PHP_MIN_VERSION_ID..PHP_VERSION_ID_CEILING).contains(&floor.version_id()));
        }
    }

    #[test]
    fn errors_name_their_codes() {
        let text = check_php_release("8.5.10").unwrap_err().to_string();
        assert!(
            text.starts_with("RIPHT_PHP_SECURITY_FLOOR: PHP 8.5.10"),
            "{text}"
        );
        assert!(text.contains("8.5.12"), "{text}");
        let text = check_php_release("8.3.36").unwrap_err().to_string();
        assert!(text.starts_with("RIPHT_PHP_VERSION_OUT_OF_RANGE"), "{text}");
    }
}
