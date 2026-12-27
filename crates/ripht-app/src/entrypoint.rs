//! Auto-detecting PHP web front controllers and console scripts from a
//! project's directory layout.

use std::fs::File;
use std::io::{Read, Result as IoResult};
use std::path::{Component, Path, PathBuf};

use crate::{DiscoveryError, ProjectPath};

const SCRIPT_PROBE_BYTES: u64 = 256;
const CONSOLE_CANDIDATES: &[&str] = &["artisan", "bin/console", "console", "bin/app"];
const PUBLIC_ROOT_CANDIDATES: &[&str] = &["public", "web", "htdocs", "www"];

/// Ordered list of candidate paths used to locate a project's console script
/// and web front controller.
///
/// [`EntrypointPolicy::default`] checks common PHP project layouts in order:
/// - Console scripts: `artisan`, `bin/console`, `console`, `bin/app`
/// - Public web roots (containing `index.php`): `public`, `web`, `htdocs`, `www`
///
/// The first matching entry in each list wins. A candidate console file matches
/// if it ends in `.php`, begins with `<?php`, or starts with a `#!` shebang
/// containing `php`. Symlinks that resolve outside the project root are ignored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntrypointPolicy {
    console_candidates: Vec<PathBuf>,
    public_root_candidates: Vec<PathBuf>,
}

impl EntrypointPolicy {
    /// Creates a custom discovery policy from project-relative candidate paths.
    ///
    /// Leading `./` components are stripped during validation.
    ///
    /// # Errors
    ///
    /// Returns:
    /// - [`DiscoveryError::EntrypointPathContainsNul`] if any path contains `\0`,
    /// - [`DiscoveryError::InvalidEntrypointPathEncoding`] if any path is not
    ///   valid UTF-8, or
    /// - [`DiscoveryError::InvalidProjectRelativePath`] if any path is empty,
    ///   absolute, or contains `..`.
    pub fn try_new(
        console_candidates: Vec<PathBuf>,
        public_root_candidates: Vec<PathBuf>,
    ) -> Result<Self, DiscoveryError> {
        Ok(Self {
            console_candidates: validate_candidates(console_candidates)?,
            public_root_candidates: validate_candidates(public_root_candidates)?,
        })
    }

    /// Returns the candidate console script paths in the order they are checked.
    pub fn console_candidates(&self) -> &[PathBuf] {
        &self.console_candidates
    }

    /// Returns the candidate public-directory paths in the order they are checked.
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

/// A PHP CLI script detected inside a project (such as `artisan` or `bin/console`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsoleEntrypoint {
    script: ProjectPath,
}

impl ConsoleEntrypoint {
    /// Returns the discovered console script path.
    ///
    /// When project files can change on disk after discovery, re-validate the
    /// path before executing it.
    pub fn script(&self) -> &ProjectPath {
        &self.script
    }
}

/// A public web directory and its `index.php` front controller detected inside
/// a project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebEntrypoint {
    public_root: ProjectPath,
    front_controller: ProjectPath,
}

impl WebEntrypoint {
    /// Returns the discovered public directory (for example, `public`).
    pub fn public_root(&self) -> &ProjectPath {
        &self.public_root
    }

    /// Returns the discovered front controller (for example, `public/index.php`).
    ///
    /// When project files can change on disk after discovery, re-validate the
    /// path before executing it.
    pub fn front_controller(&self) -> &ProjectPath {
        &self.front_controller
    }
}

/// The console and web PHP entrypoints found under a project root.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Entrypoints {
    console: Option<ConsoleEntrypoint>,
    web: Option<WebEntrypoint>,
}

impl Entrypoints {
    /// Returns the first console candidate that exists inside the project root
    /// and looks like a PHP script (`.php` extension, `<?php` opening tag, or
    /// PHP `#!` shebang).
    pub fn console(&self) -> Option<&ConsoleEntrypoint> {
        self.console.as_ref()
    }

    /// Returns the first public-directory candidate inside the project root
    /// that contains an `index.php` file.
    pub fn web(&self) -> Option<&WebEntrypoint> {
        self.web.as_ref()
    }

    pub(crate) fn console_paths(&self) -> Option<(&Path, &Path)> {
        self.console
            .as_ref()
            .map(|entry| (entry.script().declared(), entry.script().absolute()))
    }

    pub(crate) fn web_paths(&self) -> Option<(&Path, &Path, &Path, &Path)> {
        self.web.as_ref().map(|entry| {
            (
                entry.public_root().declared(),
                entry.public_root().absolute(),
                entry.front_controller().declared(),
                entry.front_controller().absolute(),
            )
        })
    }
}

/// Scans `root` for console and web PHP entrypoints using `policy`.
///
/// Use this when you need custom candidate paths instead of the defaults applied
/// by [`App::discover`](crate::App::discover).
///
/// # Examples
///
/// ```rust
/// use std::fs;
/// use std::path::Path;
/// use ripht_app::{EntrypointPolicy, discover_entrypoints};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = tempfile::tempdir()?;
/// fs::create_dir_all(dir.path().join("public"))?;
/// fs::write(dir.path().join("public/index.php"), "<?php echo 'ok';")?;
/// fs::create_dir_all(dir.path().join("bin"))?;
/// fs::write(dir.path().join("bin/console"), "#!/usr/bin/env php\n<?php\n")?;
///
/// let found = discover_entrypoints(dir.path(), &EntrypointPolicy::default())?;
/// assert_eq!(
///     found.web().unwrap().front_controller().declared(),
///     Path::new("public/index.php")
/// );
/// assert_eq!(
///     found.console().unwrap().script().declared(),
///     Path::new("bin/console")
/// );
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns [`DiscoveryError::PathContainsNul`],
/// [`DiscoveryError::ResolveProjectPath`], or
/// [`DiscoveryError::ProjectPathNotDirectory`] if `root` is not an existing
/// directory.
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
        script: ProjectPath::resolved(relative.to_path_buf(), path),
    })
}

fn web_entrypoint(root: &Path, relative: &Path) -> Option<WebEntrypoint> {
    let public_root_path = resolve_contained_directory(root, &root.join(relative))?;
    let front_controller = relative.join("index.php");
    let front_controller_path = resolve_contained_file(root, &root.join(&front_controller))?;

    Some(WebEntrypoint {
        public_root: ProjectPath::resolved(relative.to_path_buf(), public_root_path),
        front_controller: ProjectPath::resolved(front_controller, front_controller_path),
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
