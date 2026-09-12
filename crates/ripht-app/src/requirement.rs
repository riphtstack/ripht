/// Which Composer dependency set declared a requirement.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RequirementScope {
    /// The production `require` dependency set.
    Production,
    /// The development `require-dev` dependency set.
    Development,
}

/// One Composer package requirement.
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

    /// Returns the Composer package name.
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Returns the declared Composer version constraint.
    pub fn constraint(&self) -> &str {
        &self.constraint
    }

    /// Returns the dependency set that declared this requirement.
    pub fn scope(&self) -> RequirementScope {
        self.scope
    }
}
