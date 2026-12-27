//! Parsing `composer.json` for package metadata, autoload maps, vendor paths,
//! and dependency requirements.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::{ComposerLocation, DiscoveryError, ProjectPath, Requirement, RequirementScope};

/// One PSR-4 namespace-to-directory mapping from `composer.json`.
///
/// For example, `"App\\": "src/"` produces a `Psr4Root` whose
/// [`namespace`](Self::namespace) is `"App\\"` and whose [`path`](Self::path)
/// points to `src/`. When a single namespace maps to an array of directories in
/// `composer.json`, one `Psr4Root` is created per directory.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Psr4Root {
    namespace: String,
    path: ProjectPath,
}

/// One PSR-0 namespace-to-directory mapping from `composer.json`.
///
/// When a single namespace maps to an array of directories in `composer.json`,
/// one `Psr0Root` is created per directory.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Psr0Root {
    namespace: String,
    path: ProjectPath,
}

impl Psr0Root {
    /// Returns the namespace or class prefix as written in `composer.json`.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Returns the directory mapped to this prefix.
    pub fn path(&self) -> &ProjectPath {
        &self.path
    }
}

impl Psr4Root {
    /// Returns the namespace prefix as written in `composer.json`, including
    /// its trailing backslash (for example, `"App\\"`).
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Returns the directory mapped to this namespace prefix.
    pub fn path(&self) -> &ProjectPath {
        &self.path
    }
}

/// Autoload rules parsed from either `"autoload"` or `"autoload-dev"` in
/// `composer.json`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ComposerAutoload {
    psr0: Vec<Psr0Root>,
    psr4: Vec<Psr4Root>,
    classmap: Vec<ProjectPath>,
    files: Vec<ProjectPath>,
}

impl ComposerAutoload {
    /// Returns the `"psr-0"` namespace-to-directory mappings.
    pub fn psr0(&self) -> &[Psr0Root] {
        &self.psr0
    }

    /// Returns the `"psr-4"` namespace-to-directory mappings.
    pub fn psr4(&self) -> &[Psr4Root] {
        &self.psr4
    }

    /// Returns the directories and files listed under `"classmap"`.
    pub fn classmap(&self) -> &[ProjectPath] {
        &self.classmap
    }

    /// Returns the PHP files listed under `"files"` that Composer includes on
    /// every request.
    pub fn files(&self) -> &[ProjectPath] {
        &self.files
    }
}

/// Parsed metadata from a project's `composer.json`.
///
/// Accessed via [`ProjectDescriptor::composer`](crate::ProjectDescriptor::composer)
/// or parsed directly from a [`ComposerLocation`] with [`parse_composer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerProject {
    path: ProjectPath,
    package: Option<String>,
    vendor_directory: PathBuf,
    autoload: ComposerAutoload,
    development_autoload: ComposerAutoload,
    requirements: Vec<Requirement>,
    requirement_names: Vec<(String, RequirementScope)>,
}

impl ComposerProject {
    pub(crate) fn read(root: &Path, path: PathBuf) -> Result<(Self, Vec<u8>), DiscoveryError> {
        let contents =
            std::fs::read_to_string(&path).map_err(|source| DiscoveryError::ReadComposer {
                path: path.clone(),
                source,
            })?;
        let manifest: Value =
            serde_json::from_str(&contents).map_err(|source| DiscoveryError::InvalidComposer {
                path: path.clone(),
                source,
            })?;

        let vendor_directory = manifest
            .get("config")
            .and_then(|config| config.get("vendor-dir"))
            .and_then(Value::as_str)
            .map(|declared| {
                ProjectPath::from_declared(root, declared)
                    .absolute()
                    .to_path_buf()
            })
            .unwrap_or_else(|| root.join("vendor"));
        let package = manifest
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let autoload = parse_autoload(root, manifest.get("autoload"));
        let development_autoload = parse_autoload(root, manifest.get("autoload-dev"));
        let (requirements, requirement_names) = parse_requirements(&manifest);

        Ok((
            Self {
                path: ProjectPath::resolved(PathBuf::from("composer.json"), path),
                package,
                vendor_directory,
                autoload,
                development_autoload,
                requirements,
                requirement_names,
            },
            contents.into_bytes(),
        ))
    }

    /// Returns the absolute path to the parsed `composer.json` file.
    pub fn path(&self) -> &Path {
        self.path.absolute()
    }

    /// Returns the `"name"` field from `composer.json` (such as `"acme/app"`),
    /// or `None` if omitted or not a string.
    pub fn package(&self) -> Option<&str> {
        self.package.as_deref()
    }

    /// Returns the absolute vendor directory, honoring `"config.vendor-dir"`
    /// when set and defaulting to `<project-root>/vendor`.
    pub fn vendor_directory(&self) -> &Path {
        &self.vendor_directory
    }

    /// Returns the production `"autoload"` mappings.
    pub fn autoload(&self) -> &ComposerAutoload {
        &self.autoload
    }

    /// Returns the development `"autoload-dev"` mappings.
    pub fn development_autoload(&self) -> &ComposerAutoload {
        &self.development_autoload
    }

    /// Returns every string-valued requirement from `"require"` and
    /// `"require-dev"`.
    pub fn requirements(&self) -> &[Requirement] {
        &self.requirements
    }

    /// Reports whether `package` appears as a key in `require`
    /// ([`RequirementScope::Production`]) or `require-dev`
    /// ([`RequirementScope::Development`]).
    pub fn declares_requirement(&self, package: &str, scope: RequirementScope) -> bool {
        self.requirement_names
            .iter()
            .any(|(name, declared_scope)| name == package && *declared_scope == scope)
    }
}

/// Reads and parses the `composer.json` file found by
/// [`locate_composer_from`](crate::locate_composer_from).
///
/// # Errors
///
/// Returns [`DiscoveryError::ReadComposer`] if the file cannot be read, or
/// [`DiscoveryError::InvalidComposer`] if its contents are not valid JSON.
pub fn parse_composer(location: &ComposerLocation) -> Result<ComposerProject, DiscoveryError> {
    ComposerProject::read(location.root().path(), location.path().to_path_buf())
        .map(|(project, _)| project)
}

fn parse_autoload(root: &Path, value: Option<&Value>) -> ComposerAutoload {
    let Some(object) = value.and_then(Value::as_object) else {
        return ComposerAutoload::default();
    };

    let psr0 = object
        .get("psr-0")
        .and_then(Value::as_object)
        .map_or_else(Vec::new, |mappings| {
            mappings
                .iter()
                .flat_map(|(namespace, paths)| {
                    strings(paths).into_iter().map(|declared| Psr0Root {
                        namespace: namespace.clone(),
                        path: ProjectPath::from_declared(root, declared),
                    })
                })
                .collect()
        });
    let mut psr4 = Vec::new();
    if let Some(mappings) = object.get("psr-4").and_then(Value::as_object) {
        for (namespace, paths) in mappings {
            for declared in strings(paths) {
                psr4.push(Psr4Root {
                    namespace: namespace.clone(),
                    path: ProjectPath::from_declared(root, declared),
                });
            }
        }
    }

    ComposerAutoload {
        psr0,
        psr4,
        classmap: object
            .get("classmap")
            .map_or_else(Vec::new, strings)
            .into_iter()
            .map(|path| ProjectPath::from_declared(root, path))
            .collect(),
        files: object
            .get("files")
            .map_or_else(Vec::new, strings)
            .into_iter()
            .map(|path| ProjectPath::from_declared(root, path))
            .collect(),
    }
}

fn strings(value: &Value) -> Vec<&str> {
    match value {
        Value::String(value) => vec![value],
        Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn parse_requirements(manifest: &Value) -> (Vec<Requirement>, Vec<(String, RequirementScope)>) {
    let mut requirements = Vec::new();
    let mut names = Vec::new();

    for (key, scope) in [
        ("require", RequirementScope::Production),
        ("require-dev", RequirementScope::Development),
    ] {
        let Some(entries) = manifest.get(key).and_then(Value::as_object) else {
            continue;
        };

        names.extend(entries.keys().cloned().map(|package| (package, scope)));
        requirements.extend(entries.iter().filter_map(|(package, value)| {
            value
                .as_str()
                .map(|constraint| Requirement::new(package.clone(), constraint.to_owned(), scope))
        }));
    }

    (requirements, names)
}
