//! Package dependencies parsed from `composer.json`'s `require` and
//! `require-dev` sections.

/// Which `composer.json` section declared a package requirement.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RequirementScope {
    /// Declared under `"require"` (needed at runtime in production).
    Production,
    /// Declared under `"require-dev"` (needed only during development and testing).
    Development,
}

/// One package version requirement from `composer.json`.
///
/// Each entry holds a package name (such as `"php"`, `"ext-mbstring"`, or
/// `"vendor/package"`), its raw Composer constraint string (such as `"^8.4"`),
/// and whether it came from `require` or `require-dev`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Requirement {
    package: String,
    constraint: String,
    scope: RequirementScope,
}

impl Requirement {
    pub(crate) fn new(package: String, constraint: String, scope: RequirementScope) -> Self {
        Self {
            package,
            constraint,
            scope,
        }
    }

    /// Returns the Composer package or platform requirement name (for example,
    /// `"php"` or `"monolog/monolog"`).
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Returns the raw Composer version constraint string (for example, `"^8.4"`).
    pub fn constraint(&self) -> &str {
        &self.constraint
    }

    /// Returns whether this requirement came from `require` or `require-dev`.
    pub fn scope(&self) -> RequirementScope {
        self.scope
    }
}
