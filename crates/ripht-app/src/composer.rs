use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::{ComposerLocation, DiscoveryError, Requirement, RequirementScope};

/// An absolute path derived from Composer metadata.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ComposerPath {
    declared: PathBuf,
    path: PathBuf,
}

impl ComposerPath {
    fn from_declared(root: &Path, declared: impl Into<PathBuf>) -> Self {
        let declared = declared.into();
        let path = if declared.is_absolute() {
            normalize_path(&declared)
        } else {
            normalize_path(&root.join(&declared))
        };

        Self { declared, path }
    }

    pub(crate) fn manifest(path: PathBuf) -> Self {
        Self {
            declared: PathBuf::from("composer.json"),
            path,
        }
    }

    /// Returns the value declared in `composer.json`.
    pub fn declared(&self) -> &Path {
        &self.declared
    }

    /// Returns the absolute, lexically normalized path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// One PSR-4 namespace-to-directory mapping.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Psr4Root {
    namespace: String,
    path: ComposerPath,
}

/// One PSR-0 namespace-to-directory mapping.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Psr0Root {
    namespace: String,
    path: ComposerPath,
}

impl Psr0Root {
    /// Returns the namespace prefix.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Returns the mapped source path.
    pub fn path(&self) -> &ComposerPath {
        &self.path
    }
}

impl Psr4Root {
    /// Returns the namespace prefix, including its declared trailing separator.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Returns the mapped source path.
    pub fn path(&self) -> &ComposerPath {
        &self.path
    }
}

/// Composer autoload source maps from one dependency scope.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ComposerAutoload {
    psr0: Vec<Psr0Root>,
    psr4: Vec<Psr4Root>,
    classmap: Vec<ComposerPath>,
    files: Vec<ComposerPath>,
}

impl ComposerAutoload {
    /// Returns the PSR-0 namespace roots.
    pub fn psr0(&self) -> &[Psr0Root] {
        &self.psr0
    }

    /// Returns the PSR-4 namespace roots.
    pub fn psr4(&self) -> &[Psr4Root] {
        &self.psr4
    }

    /// Returns the classmap source paths.
    pub fn classmap(&self) -> &[ComposerPath] {
        &self.classmap
    }

    /// Returns the files Composer loads eagerly.
    pub fn files(&self) -> &[ComposerPath] {
        &self.files
    }
}

/// Parsed metadata from one Composer project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerProject {
    path: ComposerPath,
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
            .map(|declared| ComposerPath::from_declared(root, declared).path)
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
                path: ComposerPath::manifest(path),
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

    /// Returns the selected `composer.json` path.
    pub fn path(&self) -> &Path {
        self.path.path()
    }

    /// Returns the Composer package name when it is a string.
    pub fn package(&self) -> Option<&str> {
        self.package.as_deref()
    }

    /// Returns Composer's configured vendor directory or `<root>/vendor`.
    pub fn vendor_directory(&self) -> &Path {
        &self.vendor_directory
    }

    /// Returns production autoload source maps.
    pub fn autoload(&self) -> &ComposerAutoload {
        &self.autoload
    }

    /// Returns development autoload source maps.
    pub fn development_autoload(&self) -> &ComposerAutoload {
        &self.development_autoload
    }

    /// Returns production and development package requirements.
    pub fn requirements(&self) -> &[Requirement] {
        &self.requirements
    }

    /// Returns whether a dependency set contains a package key.
    pub fn declares_requirement(&self, package: &str, scope: RequirementScope) -> bool {
        self.requirement_names
            .iter()
            .any(|(name, declared_scope)| name == package && *declared_scope == scope)
    }
}

/// Parses a Composer manifest returned by an ancestor lookup.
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
                        path: ComposerPath::from_declared(root, declared),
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
                    path: ComposerPath::from_declared(root, declared),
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
            .map(|path| ComposerPath::from_declared(root, path))
            .collect(),
        files: object
            .get("files")
            .map_or_else(Vec::new, strings)
            .into_iter()
            .map(|path| ComposerPath::from_declared(root, path))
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

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }

    normalized
}
