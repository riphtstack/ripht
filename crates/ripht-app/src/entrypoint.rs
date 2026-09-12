use std::fs::File;
use std::io::{Read, Result as IoResult};
use std::path::{Component, Path, PathBuf};

use crate::DiscoveryError;

const SCRIPT_PROBE_BYTES: u64 = 256;
const CONSOLE_CANDIDATES: &[&str] = &["artisan", "bin/console", "console", "bin/app"];
const PUBLIC_ROOT_CANDIDATES: &[&str] = &["public", "web", "htdocs", "www"];

/// Ordered structural rules for finding PHP entrypoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntrypointPolicy {
    console_candidates: Vec<PathBuf>,
    public_root_candidates: Vec<PathBuf>,
}

impl EntrypointPolicy {
    /// Creates a policy from validated project-relative candidate paths.
    pub fn try_new(
        console_candidates: Vec<PathBuf>,
        public_root_candidates: Vec<PathBuf>,
    ) -> Result<Self, DiscoveryError> {
        Ok(Self {
            console_candidates: validate_candidates(console_candidates)?,
            public_root_candidates: validate_candidates(public_root_candidates)?,
        })
    }

    /// Returns console candidates in discovery order.
    pub fn console_candidates(&self) -> &[PathBuf] {
        &self.console_candidates
    }

    /// Returns public-root candidates in discovery order.
    pub fn public_root_candidates(&self) -> &[PathBuf] {
        &self.public_root_candidates
    }
}

impl Default for EntrypointPolicy {
    fn default() -> Self {
        Self {
            console_candidates: CONSOLE_CANDIDATES.iter().map(PathBuf::from).collect(),
            public_root_candidates: PUBLIC_ROOT_CANDIDATES.iter().map(PathBuf::from).collect(),
        }
    }
}

/// A structurally discovered PHP console script.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsoleEntrypoint {
    relative_path: PathBuf,
    path: PathBuf,
}

impl ConsoleEntrypoint {
    /// Returns the path relative to the project root.
    pub fn relative_path(&self) -> &Path {
        &self.relative_path
    }

    /// Returns the resolved entrypoint target captured during discovery.
    ///
    /// The declared relative path may resolve differently after filesystem
    /// changes. Validate it again before execution when the project is mutable.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A structurally discovered public root and front controller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebEntrypoint {
    public_root: PathBuf,
    public_root_path: PathBuf,
    front_controller: PathBuf,
    front_controller_path: PathBuf,
}

impl WebEntrypoint {
    /// Returns the public-root path relative to the project root.
    pub fn public_root(&self) -> &Path {
        &self.public_root
    }

    /// Returns the resolved public-root target captured during discovery.
    pub fn public_root_path(&self) -> &Path {
        &self.public_root_path
    }

    /// Returns the front-controller path relative to the project root.
    pub fn front_controller(&self) -> &Path {
        &self.front_controller
    }

    /// Returns the resolved front-controller target captured during discovery.
    ///
    /// The declared relative path may resolve differently after filesystem
    /// changes. Validate it again before execution when the project is mutable.
    pub fn front_controller_path(&self) -> &Path {
        &self.front_controller_path
    }
}

/// The PHP entrypoints discovered from a project layout.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Entrypoints {
    console: Option<ConsoleEntrypoint>,
    web: Option<WebEntrypoint>,
}

impl Entrypoints {
    /// Returns the console entrypoint when a candidate is a PHP script.
    pub fn console(&self) -> Option<&ConsoleEntrypoint> {
        self.console.as_ref()
    }

    /// Returns the web entrypoint when a candidate contains `index.php`.
    pub fn web(&self) -> Option<&WebEntrypoint> {
        self.web.as_ref()
    }

    pub(crate) fn console_paths(&self) -> Option<(&Path, &Path)> {
        self.console
            .as_ref()
            .map(|entry| (entry.relative_path(), entry.path()))
    }

    pub(crate) fn web_paths(&self) -> Option<(&Path, &Path, &Path, &Path)> {
        self.web.as_ref().map(|entry| {
            (
                entry.public_root(),
                entry.public_root_path(),
                entry.front_controller(),
                entry.front_controller_path(),
            )
        })
    }
}

/// Discovers console and web entrypoints using caller-supplied structural rules.
pub fn discover_entrypoints(
    root: &Path,
    policy: &EntrypointPolicy,
) -> Result<Entrypoints, DiscoveryError> {
    let root = canonical_project_root(root)?;

    Ok(discover_from_root(&root, policy))
}

pub(crate) fn discover_from_root(root: &Path, policy: &EntrypointPolicy) -> Entrypoints {
    Entrypoints {
        console: policy
            .console_candidates
            .iter()
            .find_map(|relative| console_entrypoint(root, relative)),
        web: policy
            .public_root_candidates
            .iter()
            .find_map(|relative| web_entrypoint(root, relative)),
    }
}

fn console_entrypoint(root: &Path, relative: &Path) -> Option<ConsoleEntrypoint> {
    let declared_path = root.join(relative);
    let path = resolve_contained_file(root, &declared_path)?;
    if !is_php_script(&declared_path, &path) {
        return None;
    }

    Some(ConsoleEntrypoint {
        relative_path: relative.to_path_buf(),
        path,
    })
}

fn web_entrypoint(root: &Path, relative: &Path) -> Option<WebEntrypoint> {
    let public_root_path = resolve_contained_directory(root, &root.join(relative))?;
    let front_controller = relative.join("index.php");
    let front_controller_path = resolve_contained_file(root, &root.join(&front_controller))?;

    Some(WebEntrypoint {
        public_root: relative.to_path_buf(),
        public_root_path,
        front_controller,
        front_controller_path,
    })
}

fn is_php_script(declared_path: &Path, resolved_path: &Path) -> bool {
    if declared_path
        .extension()
        .and_then(|extension| extension.to_str())
        == Some("php")
    {
        return true;
    }

    let Ok(head) = read_head(resolved_path) else {
        return false;
    };
    let Ok(head) = std::str::from_utf8(&head) else {
        return false;
    };
    let head = head.trim_start();

    head.starts_with("<?php")
        || head
            .lines()
            .next()
            .is_some_and(|line| line.starts_with("#!") && line.contains("php"))
}

fn read_head(path: &Path) -> IoResult<Vec<u8>> {
    let mut head = Vec::with_capacity(SCRIPT_PROBE_BYTES as usize);
    File::open(path)?
        .take(SCRIPT_PROBE_BYTES)
        .read_to_end(&mut head)?;

    Ok(head)
}

fn resolve_contained_file(root: &Path, path: &Path) -> Option<PathBuf> {
    resolve_contained(root, path).filter(|path| path.is_file())
}

fn resolve_contained_directory(root: &Path, path: &Path) -> Option<PathBuf> {
    resolve_contained(root, path).filter(|path| path.is_dir())
}

fn resolve_contained(root: &Path, path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    let relative = path.strip_prefix(root).ok()?;
    relative.to_str()?;

    Some(path)
}

fn canonical_project_root(path: &Path) -> Result<PathBuf, DiscoveryError> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(DiscoveryError::PathContainsNul {
            path: path.to_path_buf(),
        });
    }

    let path = path
        .canonicalize()
        .map_err(|source| DiscoveryError::ResolveProjectPath {
            path: path.to_path_buf(),
            source,
        })?;
    if !path.is_dir() {
        return Err(DiscoveryError::ProjectPathNotDirectory { path });
    }

    Ok(path)
}

fn validate_candidates(candidates: Vec<PathBuf>) -> Result<Vec<PathBuf>, DiscoveryError> {
    candidates.into_iter().map(validate_candidate).collect()
}

fn validate_candidate(path: PathBuf) -> Result<PathBuf, DiscoveryError> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(DiscoveryError::EntrypointPathContainsNul { path });
    }
    if path.to_str().is_none() {
        return Err(DiscoveryError::InvalidEntrypointPathEncoding { path });
    }
    if path.as_os_str().is_empty()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(DiscoveryError::InvalidProjectRelativePath { path });
    }

    let normalized = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect::<PathBuf>();
    if normalized.as_os_str().is_empty() {
        return Err(DiscoveryError::InvalidProjectRelativePath { path });
    }

    Ok(normalized)
}
