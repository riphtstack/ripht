//! The extensions a runtime probe expects beyond the static closure.

/// Extensions the staged `bin/php` reports beyond the static closure, for every
/// PHP version.
///
/// The runtime probe requires the loaded set to equal the build lock's static
/// closure plus [`core_loaded_extensions`], each name lowercased with any `Zend `
/// prefix removed. These are the fixed core set of the PHP source tree, present
/// whatever the provider selects. Observed on PHP 8.5.10 with
/// `bin/php -n -r 'echo json_encode(get_loaded_extensions());'`: 53 loaded
/// names, which are these 9, plus [`PHP_8_5_CORE_LOADED_EXTENSIONS`], plus a
/// 41-name provider closure.
///
/// - `core`: the Zend engine module, reported as `Core`.
/// - `date`, `hash`, `json`, `pcre`, `random`, `spl`, `standard`: extensions
///   reported under these names by every observed build.
/// - `reflection`: reported as `Reflection`.
///
/// The embed SAPI's own `ripht` module (`ripht_module.c`) is not listed: the
/// embed engine registers it, and this probe executes the CLI binary, which
/// never reports it.
const CORE_LOADED_EXTENSIONS: [&str; 9] = [
    "core",
    "date",
    "hash",
    "json",
    "pcre",
    "random",
    "reflection",
    "spl",
    "standard",
];

/// Extensions PHP 8.5 reports in addition to [`CORE_LOADED_EXTENSIONS`]: the
/// Lexbor library extension, the URI extension, and OPcache, which 8.5 builds
/// into every PHP. Before 8.5 a recipe lists `opcache` like any extension.
const PHP_8_5_CORE_LOADED_EXTENSIONS: [&str; 3] = ["lexbor", "opcache", "uri"];

/// The extensions a `bin/php` of `php_version` reports beyond the static closure.
///
/// Measured on PHP 8.5.10 and on 8.6.0beta3, which report the same set. Versions
/// before 8.5 get the shared core set, which is that measurement minus the three
/// names 8.5 added; it was not measured on any 8.4 build. Later versions get the
/// same set, unmeasured, so a build that reports another name fails with
/// [`crate::StaticPhpCliPrefixError::UnexpectedRuntimeExtension`] until the set is
/// measured for that version.
pub(crate) fn core_loaded_extensions(php_version: &str) -> Vec<&'static str> {
    let mut names = CORE_LOADED_EXTENSIONS.to_vec();

    if php_version_is_at_least(php_version, (8, 5)) {
        names.extend(PHP_8_5_CORE_LOADED_EXTENSIONS);
    }

    names
}

/// Whether the `major.minor.patch` version `php_version` is `minimum` or later.
///
/// A version that does not start with two numbers is older than every minimum;
/// recipe validation refuses such a version before any probe runs.
fn php_version_is_at_least(php_version: &str, minimum: (u32, u32)) -> bool {
    let mut components = php_version.split('.').map(str::parse::<u32>);

    matches!(
        (components.next(), components.next()),
        (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= minimum
    )
}

#[cfg(test)]
mod core_extension_tests {
    use super::*;

    #[test]
    fn php_8_5_and_later_add_lexbor_and_uri_to_the_core_set() {
        for version in ["8.5.0", "8.5.10", "8.6.0", "8.6.0beta3", "9.0.0", "10.0.1"] {
            let names = core_loaded_extensions(version);

            assert_eq!(names.len(), 12, "{version}");
            assert!(names.contains(&"lexbor"), "{version}");
            assert!(names.contains(&"uri"), "{version}");
        }
    }

    /// What a PHP 8.6.0beta3 CLI reports with no extension beyond the core, measured
    /// 2026-09-24 and filtered to the names outside a static closure.
    #[test]
    fn php_8_6_reports_the_measured_core_set() {
        let mut names = core_loaded_extensions("8.6.0beta3");
        names.sort_unstable();

        assert_eq!(
            names,
            [
                "core",
                "date",
                "hash",
                "json",
                "lexbor",
                "opcache",
                "pcre",
                "random",
                "reflection",
                "spl",
                "standard",
                "uri"
            ],
        );
    }

    #[test]
    fn php_before_8_5_has_neither_lexbor_nor_uri_nor_builtin_opcache() {
        for version in ["8.4.1", "8.4.99", "8.0.0", "7.4.33"] {
            let names = core_loaded_extensions(version);

            assert_eq!(names.len(), 9, "{version}");
            assert!(!names.contains(&"lexbor"), "{version}");
            assert!(!names.contains(&"uri"), "{version}");
            assert!(!names.contains(&"opcache"), "{version}");
        }
    }

    #[test]
    fn a_version_that_is_not_numeric_gets_the_older_set() {
        for version in ["", "8", "eight.five.0", "8.x.0"] {
            assert_eq!(core_loaded_extensions(version).len(), 9, "{version:?}");
        }
    }
}
