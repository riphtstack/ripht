//! PHP version parsing and branch security-floor validation.
//!
//! Ripht links against non-thread-safe PHP 8.4, 8.5, or 8.6 builds at or above
//! each branch's [`PHP_SECURITY_FLOOR`]. Use [`ensure_php_release`] to validate
//! a version string on its own, or [`ensure_prefix_release`] to verify a full
//! PHP installation prefix on disk.

use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::build_contract::{PHP_VERSION_HEADER, php_include_dir, php_version_id};

/// Minimum accepted PHP version on each supported branch (`8.4`, `8.5`, `8.6`).
///
/// Every entry is the first release on its branch carrying all published PHP
/// security fixes. Any PHP prefix, build recipe, or artifact below its branch's
/// floor is refused by [`ensure_php_release`] and [`ensure_prefix_release`].
///
/// ```rust
/// use ripht_runtime_manifest::{PHP_SECURITY_FLOOR, security_floor};
///
/// for (branch, expected) in PHP_SECURITY_FLOOR {
///     let floor = security_floor(branch).expect("supported branch");
///     assert_eq!(floor.to_string(), expected);
/// }
/// ```
pub const PHP_SECURITY_FLOOR: [(&str, &str); 3] =
    [("8.4", "8.4.29"), ("8.5", "8.5.14"), ("8.6", "8.6.1")];
/// Lowest `PHP_VERSION_ID` (`80400`, PHP 8.4.0) supported by Ripht's C FFI
/// bindings.
pub const PHP_MIN_VERSION_ID: u32 = 80_400;
/// Exclusive upper bound on `PHP_VERSION_ID` (`80700`, PHP 8.7.0) past the
/// supported branches.
pub const PHP_VERSION_ID_CEILING: u32 = 80_700;

/// Parsed PHP release number, ordered the same way `php-src` orders release
/// tags.
///
/// Pre-releases sort before the general-availability release of the same patch
/// version: `8.6.0alpha1 < 8.6.0beta3 < 8.6.0RC4 < 8.6.0 < 8.6.1`.
///
/// ```rust
/// use ripht_runtime_manifest::PhpRelease;
///
/// let rc = PhpRelease::parse("8.6.0RC4").unwrap();
/// let ga = PhpRelease::parse("8.6.0").unwrap();
/// assert!(rc < ga);
/// assert!(!rc.is_general_availability());
/// assert!(ga.is_general_availability());
/// assert_eq!(ga.version_id(), 80_600);
/// ```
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
    /// Parses a PHP release tag such as `"8.5.14"`, `"8.6.0beta3"`, or
    /// `"8.6.0RC4"`.
    ///
    /// Returns `None` for branch-only strings (`"8.5"`), development builds
    /// (`"8.6.0-dev"`), leading zeros, or unrecognized suffixes.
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

    /// Returns the `major.minor` branch string, such as `"8.5"`.
    pub fn branch(&self) -> String {
        format!("{}.{}", self.major, self.minor)
    }

    /// Returns the numeric `PHP_VERSION_ID` value PHP defines for this release
    /// (for example, `80514` for PHP 8.5.14).
    pub fn version_id(&self) -> u32 {
        self.major * 10_000 + self.minor * 100 + self.patch
    }

    /// Returns `true` for a general-availability release, or `false` for an
    /// `alpha`, `beta`, or `RC` pre-release.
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

/// Error returned when a PHP version string cannot be built, linked, or shipped.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PhpReleaseError {
    /// The version string is not a valid PHP release tag (for example, `"8.5"`
    /// or `"8.6.0-dev"`).
    Unparsable(String),
    /// The release belongs to a PHP branch outside `8.4`, `8.5`, and `8.6`.
    UnsupportedBranch(PhpRelease),
    /// The release is older than its branch's [`PHP_SECURITY_FLOOR`].
    BelowSecurityFloor {
        /// The rejected release.
        release: PhpRelease,
        /// The minimum accepted release on the same branch.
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

/// Returns the minimum accepted release for a PHP branch (`"8.4"`, `"8.5"`, or
/// `"8.6"`), or `None` for any unsupported branch.
pub fn security_floor(branch: &str) -> Option<PhpRelease> {
    PHP_SECURITY_FLOOR
        .iter()
        .find(|(candidate, _)| *candidate == branch)
        .and_then(|(_, floor)| PhpRelease::parse(floor))
}

/// Validates that `version` is a supported PHP release at or above its branch's
/// [`PHP_SECURITY_FLOOR`].
///
/// # Errors
///
/// - [`PhpReleaseError::Unparsable`] — `version` is not a full PHP release
///   string (for example, `"8.5"` or `"8.5.0-dev"`).
/// - [`PhpReleaseError::UnsupportedBranch`] — `version` is not on PHP 8.4, 8.5,
///   or 8.6.
/// - [`PhpReleaseError::BelowSecurityFloor`] — `version` predates the patched
///   floor for its branch.
///
/// # Example
///
/// ```rust
/// use ripht_runtime_manifest::{PhpReleaseError, ensure_php_release};
///
/// let ok = ensure_php_release("8.5.14")?;
/// assert_eq!(ok.to_string(), "8.5.14");
///
/// assert!(matches!(
///     ensure_php_release("8.5.13"),
///     Err(PhpReleaseError::BelowSecurityFloor { .. })
/// ));
/// assert!(matches!(
///     ensure_php_release("8.3.36"),
///     Err(PhpReleaseError::UnsupportedBranch(_))
/// ));
/// # Ok::<(), PhpReleaseError>(())
/// ```
pub fn ensure_php_release(version: &str) -> Result<PhpRelease, PhpReleaseError> {
    let release =
        PhpRelease::parse(version).ok_or_else(|| PhpReleaseError::Unparsable(version.into()))?;
    let floor =
        security_floor(&release.branch()).ok_or(PhpReleaseError::UnsupportedBranch(release))?;
    if release < floor {
        return Err(PhpReleaseError::BelowSecurityFloor { release, floor });
    }
    Ok(release)
}

/// Reads the `#define PHP_VERSION "..."` value from `prefix`'s
/// `main/php_version.h`, returning `None` if the header is missing or
/// unreadable.
pub fn php_version(prefix: &Path) -> Option<String> {
    let text = fs::read_to_string(php_include_dir(prefix)?.join(PHP_VERSION_HEADER)).ok()?;
    text.lines().find_map(|line| {
        line.strip_prefix("#define PHP_VERSION \"")?
            .strip_suffix('"')
            .map(str::to_string)
    })
}

/// Error returned when a PHP installation prefix on disk cannot be linked.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PrefixReleaseError {
    /// The prefix's `main/php_version.h` does not declare a readable
    /// `PHP_VERSION` string.
    VersionUnreadable(PathBuf),
    /// The declared PHP version failed [`ensure_php_release`].
    Release(PhpReleaseError),
    /// One of the prefix's configuration headers defines `ZTS` (thread-safe
    /// PHP); Ripht requires a non-thread-safe build.
    ThreadSafe(PathBuf),
    /// A configuration header, which is where `ZTS` is defined, is missing or
    /// can't be read.
    ConfigHeaderUnreadable {
        /// The header that was opened.
        header: PathBuf,
        /// The operating-system error.
        reason: String,
    },
    /// `PHP_VERSION_ID` in `main/php_version.h` does not match the numeric ID
    /// implied by `PHP_VERSION`.
    VersionIdMismatch {
        /// The parsed `PHP_VERSION` string.
        release: PhpRelease,
        /// The `PHP_VERSION_ID` read from the header, if present.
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
            Self::ConfigHeaderUnreadable { header, reason } => write!(
                formatter,
                "RIPHT_PHP_CONFIG_HEADER_UNREADABLE: {} tells whether PHP is thread-safe and can't be read: {reason}",
                header.display()
            ),
            Self::VersionIdMismatch {
                release,
                version_id,
            } => {
                write!(
                    formatter,
                    "RIPHT_PHP_VERSION_ID_MISMATCH: PHP_VERSION {release} requires PHP_VERSION_ID {}, found ",
                    release.version_id()
                )?;

                match version_id {
                    Some(version_id) => version_id.fmt(formatter),
                    None => formatter.write_str("no PHP_VERSION_ID"),
                }
            }
        }
    }
}

impl std::error::Error for PrefixReleaseError {}

/// Validates that `prefix` holds a supported, patched, non-thread-safe PHP
/// build.
///
/// Checks `PHP_VERSION` against [`PHP_SECURITY_FLOOR`], verifies that
/// `PHP_VERSION_ID` agrees with `PHP_VERSION`, and reads the headers in
/// `config_headers` (relative to the prefix's PHP include directory) to ensure
/// `ZTS` is not defined. At least one of them must exist, and each one that
/// exists must be readable.
///
/// # Errors
///
/// Returns [`PrefixReleaseError`] when the version header is unreadable, the
/// version is unsupported or below its security floor, `PHP_VERSION_ID`
/// disagrees with `PHP_VERSION`, or the config headers define `ZTS` or can't be
/// read.
pub fn ensure_prefix_release(
    prefix: &Path,
    config_headers: &[&str],
) -> Result<PhpRelease, PrefixReleaseError> {
    let version = php_version(prefix)
        .ok_or_else(|| PrefixReleaseError::VersionUnreadable(prefix.to_path_buf()))?;
    let release = ensure_php_release(&version).map_err(PrefixReleaseError::Release)?;
    let version_id = php_version_id(prefix);
    if version_id != Some(release.version_id()) {
        return Err(PrefixReleaseError::VersionIdMismatch {
            release,
            version_id,
        });
    }
    let include_dir = php_include_dir(prefix)
        .ok_or_else(|| PrefixReleaseError::VersionUnreadable(prefix.to_path_buf()))?;
    let mut missing = None;
    let mut inspected = false;
    for header in config_headers {
        let path = include_dir.join(header);
        match fs::read(&path) {
            Ok(text) => {
                if String::from_utf8_lossy(&text).lines().any(defines_zts) {
                    return Err(PrefixReleaseError::ThreadSafe(path));
                }
                inspected = true;
            }
            Err(error) => {
                let unreadable = PrefixReleaseError::ConfigHeaderUnreadable {
                    header: path,
                    reason: error.to_string(),
                };
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(unreadable);
                }
                missing.get_or_insert(unreadable);
            }
        }
    }

    match missing {
        Some(missing) if !inspected => Err(missing),
        _ => Ok(release),
    }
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
        for accepted in ["8.4.29", "8.4.30", "8.5.14", "8.5.15", "8.6.1", "8.6.2"] {
            assert_eq!(
                ensure_php_release(accepted).map(|r| r.to_string()),
                Ok(accepted.into())
            );
        }
        for (refused, floor) in [
            ("8.4.28", "8.4.29"),
            ("8.5.13", "8.5.14"),
            ("8.6.0", "8.6.1"),
            ("8.6.0RC7", "8.6.1"),
        ] {
            assert_eq!(
                ensure_php_release(refused),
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
                ensure_php_release(version),
                Err(PhpReleaseError::UnsupportedBranch(release(version))),
                "{version}"
            );
        }
        assert!(matches!(
            ensure_php_release("8.5"),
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
        let text = ensure_php_release("8.5.10").unwrap_err().to_string();
        assert!(
            text.starts_with("RIPHT_PHP_SECURITY_FLOOR: PHP 8.5.10"),
            "{text}"
        );
        assert!(text.contains("8.5.14"), "{text}");
        let text = ensure_php_release("8.3.36").unwrap_err().to_string();
        assert!(text.starts_with("RIPHT_PHP_VERSION_OUT_OF_RANGE"), "{text}");
    }
}
