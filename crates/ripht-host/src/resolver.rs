//! Mapping incoming HTTP URLs to static files or PHP scripts.
//!
//! [`ServeResolver`] replaces nginx's `root`, `try_files`, `gzip_static`, and
//! `location ~ \.php$` rules:
//!
//! - Existing non-PHP files under `public/` are served directly for `GET` and
//!   `HEAD` (pass the resulting [`StaticPlan`] to [`static_response`](crate::static_response)).
//!   When the client sends `Accept-Encoding`, precompressed siblings (`.br`,
//!   `.gz`, `.zst`) are selected automatically.
//! - Any `.php` file under `public/`, in any letter case, runs as PHP, so keep
//!   user-uploaded files outside `public/`.
//! - Paths containing hidden segments (such as `/.env`) are rejected with
//!   `403 Forbidden`, and symlinks pointing outside `public/` are blocked.
//! - A symlink is treated as the file it leads to: one to a `.php` file runs,
//!   one to a hidden file is rejected, and so is a `.php` name that leads to a
//!   file of another type.
//! - Unmatched paths fall back to the configured front controller
//!   (`public/index.php`) in [`ServeMode::FrontController`] mode, return `404`
//!   in [`ServeMode::ScriptFile`] mode, or follow `php -S` semantics in
//!   [`ServeMode::DevelopmentServer`] mode.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use percent_encoding::percent_decode_str;
use ripht_php_protocol::has_php_extension;
use strict_path::{PathBoundary, StrictPath, StrictPathError};

use crate::config::{
    HiddenFiles, PrecompressedEncoding, ResolverConfig, ServeMode, SymlinkPolicy, TryFile,
};

#[derive(Clone)]
/// Decides whether an HTTP request serves a static file, runs a PHP script,
/// redirects, or returns an error status.
///
/// Performs path validation and filesystem lookup only; it never reads file
/// contents or runs PHP.
///
/// # Examples
///
/// ```rust
/// use ripht_host::{ResolverConfig, ServePlan, ServeRequest, ServeResolver};
///
/// # let root = tempfile::tempdir()?;
/// # std::fs::create_dir(root.path().join("public"))?;
/// # std::fs::write(root.path().join("public/index.php"), "<?php echo 'ok';")?;
/// let resolver = ServeResolver::new(root.path(), &ResolverConfig::default())?;
/// match resolver.resolve(&ServeRequest::get("/assets/app.css")) {
///     ServePlan::StaticFile(plan) => { /* pass `plan` to `static_response` */ }
///     ServePlan::PhpFrontController(plan) | ServePlan::PhpScriptFile(plan) => {
///         println!("PHP script: {}", plan.script_name);
///     }
///     other => println!("other response: {other:?}"),
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct ServeResolver {
    configured: Arc<(PathBuf, ResolverConfig)>,
    public_root: PathBoundary<PublicRoot>,
    public_dir: Arc<Dir>,
    resolution: Resolution,
    index: Vec<String>,
    try_files: Vec<TryFile>,
    hidden_files: HiddenFiles,
    symlinks: SymlinkPolicy,
    precompressed: Vec<PrecompressedEncoding>,
    range: bool,
    conditional: bool,
}

#[derive(Clone)]
/// Type marker for paths proven to remain inside the configured public root.
pub struct PublicRoot;

#[derive(Debug, Clone, PartialEq, Eq)]
/// Minimal HTTP request inputs needed by [`ServeResolver::resolve`].
pub struct ServeRequest {
    /// HTTP method (`"GET"`, `"HEAD"`, `"POST"`, etc.).
    pub method: String,
    /// Request target path and optional query string (for example `"/users?page=2"`).
    pub uri: String,
    /// Combined `Accept-Encoding` header value (empty string when absent), used
    /// to pick precompressed `.br`, `.gz`, or `.zst` static siblings.
    pub accept_encoding: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Action selected by [`ServeResolver::resolve`] for one HTTP request.
pub enum ServePlan {
    /// Serve a static file directly from disk via [`static_response`](crate::static_response).
    StaticFile(StaticPlan),
    /// Run the configured PHP front controller (`public/index.php`).
    PhpFrontController(PhpPlan),
    /// Run a specific `.php` script found under `public/` (or a `php -S` router).
    PhpScriptFile(PhpPlan),
    /// Redirect the client (for example `308` adding a trailing `/` to a directory).
    Redirect {
        /// HTTP redirect status code (such as `308`).
        status: u16,
        /// `Location` header value.
        location: String,
    },
    /// No matching file or PHP script was found (`404 Not Found`).
    NotFound,
    /// Target exists but does not support the HTTP method (`405 Method Not Allowed`).
    MethodNotAllowed {
        /// Value for the `Allow` response header (for example `"GET, HEAD"`).
        allow: &'static str,
    },
    /// Client's `Accept-Encoding` rejected every available representation (`406 Not Acceptable`).
    NotAcceptable,
    /// Request target URI is malformed (`400 Bad Request`).
    BadRequest(String),
    /// Blocked by policy such as hidden files (`/.env`) or escaping symlinks (`403 Forbidden`).
    Forbidden(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Validated static file selection handed to [`static_response`](crate::static_response).
///
/// Holds the resolved file reference (including any selected `.br`, `.gz`, or
/// `.zst` sibling), MIME type, and whether byte ranges and conditional
/// `ETag`/`Last-Modified` headers are enabled.
pub struct StaticPlan {
    source: StaticSource,
    mime: String,
    encoding: Option<&'static str>,
    range_enabled: bool,
    conditional_enabled: bool,
    vary_accept_encoding: bool,
}

/// Where a static plan's file opens from.
#[derive(Debug, Clone)]
pub(crate) enum StaticSource {
    /// Inside the public-root capability, by its path relative to the root.
    PublicRoot {
        path: StrictPath<PublicRoot>,
        public_dir: Arc<Dir>,
        relative_path: PathBuf,
    },
    /// The development server's path under the root, which a link may lead
    /// out of.
    Linked(PathBuf),
}

impl PartialEq for StaticSource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::PublicRoot {
                    path,
                    relative_path,
                    ..
                },
                Self::PublicRoot {
                    path: other_path,
                    relative_path: other_relative_path,
                    ..
                },
            ) => path == other_path && relative_path == other_relative_path,
            (Self::Linked(path), Self::Linked(other)) => path == other,
            _ => false,
        }
    }
}

impl Eq for StaticSource {}

impl StaticPlan {
    pub(crate) fn source(&self) -> &StaticSource {
        &self.source
    }

    pub(crate) fn mime(&self) -> &str {
        &self.mime
    }

    pub(crate) fn encoding(&self) -> Option<&'static str> {
        self.encoding
    }

    pub(crate) fn range_enabled(&self) -> bool {
        self.range_enabled
    }

    pub(crate) fn conditional_enabled(&self) -> bool {
        self.conditional_enabled
    }

    pub(crate) fn vary_accept_encoding(&self) -> bool {
        self.vary_accept_encoding
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Resolved script paths and CGI variables for executing one PHP request.
pub struct PhpPlan {
    /// Filesystem path to the PHP script (`SCRIPT_FILENAME`).
    pub script_filename: ScriptPath,
    /// URL path of the PHP script (`SCRIPT_NAME`, for example `"/index.php"`).
    pub script_name: String,
    /// Extra path segments after the `.php` filename (`PATH_INFO`), if any.
    pub path_info: String,
    /// Validated `public/` root directory (`DOCUMENT_ROOT`).
    pub document_root: PathBoundary<PublicRoot>,
    /// Original request path and query string (`REQUEST_URI`).
    pub request_uri: String,
    /// Query string without the leading `?` (`QUERY_STRING`).
    pub query_string: String,
    /// Extra metadata present only in [`ServeMode::DevelopmentServer`] (`php -S`) mode.
    pub development: Option<DevelopmentPlan>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A plan served as php's development server (`php -S`) serves it.
pub struct DevelopmentPlan {
    /// The router, when the server has one.
    pub router: Option<RouterPlan>,
    /// `SERVER_NAME`, when the server names one.
    pub server_name: Option<String>,
    /// The script may be reached through a link that leads out of the public
    /// root: [`SymlinkPolicy::Allow`].
    pub links_leave_root: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A PHP script's validated path: inside the public root, or for the
/// development server under [`SymlinkPolicy::Allow`], under the root as
/// written and reached through any link it holds.
pub struct ScriptPath(Located);

impl ScriptPath {
    /// The script's path.
    pub fn as_path(&self) -> &Path {
        self.0.as_path()
    }
}

impl From<StrictPath<PublicRoot>> for ScriptPath {
    fn from(path: StrictPath<PublicRoot>) -> Self {
        Self(Located::PublicRoot(path))
    }
}

/// A path the resolver found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Located {
    /// Boundary-checked inside the public root.
    PublicRoot(StrictPath<PublicRoot>),
    /// The public root joined with the request's segments; a link on the way
    /// may lead out of the root.
    Linked(PathBuf),
}

impl Located {
    fn as_path(&self) -> &Path {
        match self {
            Self::PublicRoot(path) => Path::new(path.interop_path()),
            Self::Linked(path) => path,
        }
    }

    fn is_file(&self) -> bool {
        self.as_path().is_file()
    }

    fn is_dir(&self) -> bool {
        self.as_path().is_dir()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// php's development-server router for one request.
pub struct RouterPlan {
    /// The router script, validated at startup; it may lie outside the
    /// public root.
    pub script: PathBuf,
    /// The request path resolved to a file; php names the router as
    /// `SCRIPT_FILENAME` when it did not.
    pub target_found: bool,
    /// What responds to the request when the router returns `false`.
    pub declined: RouterDecline,
}

impl RouterPlan {
    /// Whether the request's PHP script runs, in the same request, when the
    /// router declines.
    pub fn runs_script_on_decline(&self) -> bool {
        matches!(self.declined, RouterDecline::Script)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// What responds to a request whose router returned `false`, as php's
/// `php_cli_server_dispatch` decides.
pub enum RouterDecline {
    /// The request's PHP script, which the worker runs next.
    Script,
    /// The static file, which the host serves.
    File(StaticPlan),
    /// php's 405 page, for a method that does not read a file.
    MethodNotAllowed,
    /// `403 Forbidden`, for a `.php` name that leads to a file of another type.
    Forbidden,
    /// php's 404 page.
    NotFound,
}

/// The front controller's validated script and its `SCRIPT_NAME`.
#[derive(Clone)]
struct Entry {
    script: StrictPath<PublicRoot>,
    script_name: String,
}

const HIDDEN_PATH: &str = "hidden path segments are denied";

/// How a file under the public root responds to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileAccess {
    Php,
    Static,
    Denied(&'static str),
}

/// How a resolver selects plans.
#[derive(Clone)]
enum Resolution {
    FrontController(Entry),
    ScriptFile(Entry),
    DevelopmentServer {
        router: Option<PathBuf>,
        server_name: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestPath {
    request_uri: String,
    query_string: String,
    segments: Vec<String>,
    trailing_slash: bool,
}

/// Refusal returned while validating resolver configuration.
///
/// Additional variants may be added as configuration coverage expands.
/// Downstream matches must include a wildcard arm.
#[derive(Debug)]
#[non_exhaustive]
pub enum ResolverBuildError {
    /// The public root failed path-boundary validation.
    PublicRootInvalid {
        /// Resolved public-root path.
        path: PathBuf,
        /// Exact boundary validation failure.
        source: StrictPathError,
    },
    /// The public root could not be canonicalized.
    PublicRootUnresolvable {
        /// Resolved public-root path.
        path: PathBuf,
        /// Exact filesystem failure.
        source: std::io::Error,
    },
    /// The public root could not be opened as a directory capability.
    PublicRootOpen {
        /// Resolved public-root path.
        path: PathBuf,
        /// Exact filesystem failure.
        source: std::io::Error,
    },
    /// The front controller script could not be canonicalized.
    FrontControllerInvalid {
        /// Configured front controller path.
        front_controller: PathBuf,
        /// Exact filesystem failure.
        source: std::io::Error,
    },
    /// The front controller script resolves outside the public root.
    FrontControllerOutsidePublicRoot {
        /// Configured front controller path.
        front_controller: PathBuf,
        /// Canonicalized public-root path.
        public_root: PathBuf,
    },
    /// The front controller script failed strict-join validation inside the public root.
    FrontControllerEscapesPublicRoot {
        /// Configured front controller path.
        front_controller: PathBuf,
        /// Exact boundary validation failure.
        source: StrictPathError,
    },
    /// The front controller script does not resolve to a regular file.
    FrontControllerNotAFile {
        /// Configured front controller path.
        front_controller: PathBuf,
    },
    /// The front controller script does not use the `php` extension.
    FrontControllerNotPhp {
        /// Configured front controller path.
        front_controller: PathBuf,
    },
    /// The development-server router script is not an existing file.
    RouterScriptNotAFile {
        /// Configured router script path.
        router_script: PathBuf,
    },
}

impl std::fmt::Display for ResolverBuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PublicRootInvalid { path, source } => write!(
                formatter,
                "public root `{}` is invalid: {}",
                dunce::simplified(path).display(),
                boundary_cause(source)
            ),
            Self::PublicRootUnresolvable { path, source } => write!(
                formatter,
                "public root `{}` is invalid: {source}",
                dunce::simplified(path).display()
            ),
            Self::PublicRootOpen { path, source } => write!(
                formatter,
                "public root `{}` could not be opened: {source}",
                dunce::simplified(path).display()
            ),
            Self::FrontControllerInvalid {
                front_controller,
                source,
            } => write!(
                formatter,
                "front controller `{}` is invalid: {source}",
                front_controller.display()
            ),
            Self::FrontControllerOutsidePublicRoot {
                front_controller,
                public_root,
            } => write!(
                formatter,
                "front controller `{}` must resolve inside the public root `{}`",
                front_controller.display(),
                dunce::simplified(public_root).display()
            ),
            Self::FrontControllerEscapesPublicRoot {
                front_controller,
                source,
            } => write!(
                formatter,
                "front controller `{}` must resolve inside the public root: {}",
                front_controller.display(),
                boundary_cause(source)
            ),
            Self::FrontControllerNotAFile { front_controller } => write!(
                formatter,
                "front controller `{}` must resolve to a PHP file inside the public root",
                front_controller.display()
            ),
            Self::RouterScriptNotAFile { router_script } => write!(
                formatter,
                "router script `{}` must be an existing file",
                router_script.display()
            ),
            Self::FrontControllerNotPhp { front_controller } => write!(
                formatter,
                "front controller `{}` must be a PHP file",
                front_controller.display()
            ),
        }
    }
}

impl std::error::Error for ResolverBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PublicRootUnresolvable { source, .. }
            | Self::PublicRootOpen { source, .. }
            | Self::FrontControllerInvalid { source, .. } => source.source(),
            Self::PublicRootInvalid { source, .. }
            | Self::FrontControllerEscapesPublicRoot { source, .. } => source.source()?.source(),
            Self::FrontControllerOutsidePublicRoot { .. }
            | Self::FrontControllerNotAFile { .. }
            | Self::FrontControllerNotPhp { .. }
            | Self::RouterScriptNotAFile { .. } => None,
        }
    }
}

/// Why a path is refused. The whole `StrictPathError` repeats the path in its
/// canonical form and gives programming advice, and its cause for a root that is
/// missing or a file names a type of that library.
fn boundary_cause(error: &StrictPathError) -> &dyn std::fmt::Display {
    use std::io::ErrorKind;

    match error {
        StrictPathError::InvalidRestriction { source, .. }
            if source.kind() == ErrorKind::NotFound =>
        {
            &"it does not exist"
        }
        StrictPathError::InvalidRestriction { source, .. }
            if source.kind() == ErrorKind::InvalidInput =>
        {
            &"it is not a directory"
        }
        StrictPathError::InvalidRestriction { source, .. }
        | StrictPathError::PathResolutionError { source, .. } => source,
        StrictPathError::PathEscapesBoundary { .. } => &"it leads outside",
    }
}

impl ServeResolver {
    /// Validates resolver configuration relative to a project root.
    ///
    /// # Errors
    ///
    /// - [`ResolverBuildError::PublicRootInvalid`] — the public root failed
    ///   path-boundary validation.
    /// - [`ResolverBuildError::PublicRootOpen`] — the public root could not
    ///   be opened as a directory capability.
    /// - [`ResolverBuildError::FrontControllerInvalid`] — the front
    ///   controller script could not be canonicalized.
    /// - [`ResolverBuildError::PublicRootUnresolvable`] — the public root
    ///   could not be canonicalized.
    /// - [`ResolverBuildError::FrontControllerOutsidePublicRoot`] — the
    ///   canonical front controller path is not under the public root.
    /// - [`ResolverBuildError::FrontControllerEscapesPublicRoot`] — strict-join
    ///   validation of the front controller inside the public root failed.
    /// - [`ResolverBuildError::FrontControllerNotAFile`] — the front controller
    ///   does not resolve to a regular file.
    /// - [`ResolverBuildError::FrontControllerNotPhp`] — the front controller
    ///   does not use the `php` extension.
    /// - [`ResolverBuildError::RouterScriptNotAFile`] — in
    ///   [`ServeMode::DevelopmentServer`], the configured `router_script` does
    ///   not exist or is not a file.
    pub fn new(project_root: &Path, config: &ResolverConfig) -> Result<Self, ResolverBuildError> {
        let public_root_path = resolve_project_path(project_root, &config.public_root);
        let public_root =
            PathBoundary::<PublicRoot>::try_new(&public_root_path).map_err(|source| {
                ResolverBuildError::PublicRootInvalid {
                    path: public_root_path.clone(),
                    source,
                }
            })?;
        let public_dir =
            Dir::open_ambient_dir(&public_root_path, ambient_authority()).map_err(|source| {
                ResolverBuildError::PublicRootOpen {
                    path: public_root_path.clone(),
                    source,
                }
            })?;

        let resolution = match config.mode {
            ServeMode::DevelopmentServer => Resolution::DevelopmentServer {
                router: config
                    .router_script
                    .as_ref()
                    .map(|router| development_router(project_root, router))
                    .transpose()?,
                server_name: config.server_name.clone(),
            },
            mode => {
                let entry = validated_entry(project_root, &public_root_path, &public_root, config)?;
                match mode {
                    ServeMode::FrontController => Resolution::FrontController(entry),
                    _ => Resolution::ScriptFile(entry),
                }
            }
        };

        Ok(Self {
            configured: Arc::new((project_root.to_path_buf(), config.clone())),
            public_root,
            public_dir: Arc::new(public_dir),
            resolution,
            index: config.index.clone(),
            try_files: config.try_files.clone(),
            hidden_files: match config.mode {
                ServeMode::FrontController | ServeMode::ScriptFile => config.hidden_files,
                // `php -S` serves hidden files.
                ServeMode::DevelopmentServer => HiddenFiles::Allow,
            },
            symlinks: config.symlinks,
            precompressed: config.precompressed.clone(),
            range: config.range,
            conditional: config.conditional,
        })
    }

    /// Reads the configured project root again, following its links anew.
    pub(crate) fn reopen(&self) -> Result<Self, ResolverBuildError> {
        let (project_root, config) = &*self.configured;

        Self::new(project_root, config)
    }

    /// Selects a serving plan without opening or executing the target.
    pub fn resolve(&self, request: &ServeRequest) -> ServePlan {
        let parsed = match &self.resolution {
            Resolution::FrontController(_) | Resolution::ScriptFile(_) => {
                parse_request_uri(&request.uri)
            }
            Resolution::DevelopmentServer { .. } => parse_development_uri(&request.uri),
        };
        let request_path = match parsed {
            Ok(path) => path,
            Err(error) => return ServePlan::BadRequest(error),
        };

        if self.hidden_files == HiddenFiles::Deny && has_hidden_segment(&request_path.segments) {
            return ServePlan::Forbidden(HIDDEN_PATH.to_string());
        }

        match &self.resolution {
            Resolution::FrontController(entry) => {
                self.resolve_front_controller(entry, &request_path, request)
            }
            Resolution::ScriptFile(_) => self.resolve_script_file(&request_path, request),
            Resolution::DevelopmentServer { router, .. } => {
                self.resolve_development(router.as_deref(), &request_path, request)
            }
        }
    }

    /// Whether plans are resolved as php's development server resolves them.
    pub fn is_development_server(&self) -> bool {
        matches!(self.resolution, Resolution::DevelopmentServer { .. })
    }

    /// php's `php_cli_server_request_translate_vpath`: the longest existing
    /// prefix of the path, a directory's index file, the rest as path info.
    fn resolve_development(
        &self,
        router: Option<&Path>,
        request_path: &RequestPath,
        request: &ServeRequest,
    ) -> ServePlan {
        let segments = &request_path.segments;
        let mut target = None;
        for length in (0..=segments.len()).rev() {
            if let Some(path) = self.development_path(&segments[..length])
                && (path.is_file() || path.is_dir())
            {
                target = Some((path, length));
                break;
            }
        }

        let found = target.and_then(|(path, length)| {
            let mut script_segments = segments[..length].to_vec();
            if !path.is_dir() {
                return Some((path, script_segments, length));
            }
            for index in ["index.php", "index.html"] {
                script_segments.push(index.to_string());
                if let Some(path) = self.development_path(&script_segments)
                    && path.is_file()
                {
                    return Some((path, script_segments, length));
                }
                script_segments.pop();
            }
            None
        });

        let Some((path, script_segments, length)) = found else {
            let Some(router) = router else {
                return ServePlan::NotFound;
            };
            return ServePlan::PhpScriptFile(self.development_php_plan(
                Located::Linked(self.public_root_path().to_path_buf()),
                format!("/{}", segments.join("/")),
                String::new(),
                request_path,
                Some(RouterPlan {
                    script: router.to_path_buf(),
                    target_found: false,
                    declined: RouterDecline::NotFound,
                }),
            ));
        };
        let directory_index = script_segments.len() > length;

        let script_name = format!("/{}", script_segments.join("/"));
        let mut path_info = if length < segments.len() {
            format!("/{}", segments[length..].join("/"))
        } else {
            String::new()
        };
        // php stats `file/`, fails, and keeps the slash as path info.
        if request_path.trailing_slash && !directory_index {
            path_info.push('/');
        }
        let access = match &path {
            // `php -S` goes by the requested name of a link it may follow anywhere.
            Located::Linked(link) if has_php_extension(link) => FileAccess::Php,
            Located::Linked(link) => link
                .canonicalize()
                .map_or(FileAccess::Denied("path could not be resolved"), |target| {
                    self.file_access(&target, &script_segments)
                }),
            Located::PublicRoot(path) => {
                self.file_access(Path::new(path.interop_path()), &script_segments)
            }
        };
        let reads_no_file = matches!(request.method.as_str(), "DELETE" | "PUT" | "PATCH");

        let Some(router) = router else {
            return match access {
                FileAccess::Php => ServePlan::PhpScriptFile(self.development_php_plan(
                    path,
                    script_name,
                    path_info,
                    request_path,
                    None,
                )),
                FileAccess::Denied(reason) => ServePlan::Forbidden(reason.to_string()),
                FileAccess::Static if reads_no_file => ServePlan::MethodNotAllowed {
                    allow: "GET, HEAD, POST",
                },
                FileAccess::Static => {
                    ServePlan::StaticFile(self.development_static_plan(path, &script_segments))
                }
            };
        };
        let declined = match access {
            FileAccess::Php => RouterDecline::Script,
            FileAccess::Denied(_) => RouterDecline::Forbidden,
            FileAccess::Static if reads_no_file => RouterDecline::MethodNotAllowed,
            FileAccess::Static => {
                RouterDecline::File(self.development_static_plan(path.clone(), &script_segments))
            }
        };

        ServePlan::PhpScriptFile(self.development_php_plan(
            path,
            script_name,
            path_info,
            request_path,
            Some(RouterPlan {
                script: router.to_path_buf(),
                target_found: true,
                declined,
            }),
        ))
    }

    fn public_root_path(&self) -> &Path {
        Path::new(self.public_root.interop_path())
    }

    /// The development server's candidate for `segments`, as php stats the
    /// root joined with the path. Under [`SymlinkPolicy::Allow`] a link is
    /// followed wherever it leads; otherwise the path stays inside the root,
    /// and [`SymlinkPolicy::Deny`] refuses any link.
    fn development_path(&self, segments: &[String]) -> Option<Located> {
        let relative = requested_path(segments)?;
        if self.symlinks == SymlinkPolicy::Allow {
            return Some(Located::Linked(self.public_root_path().join(relative)));
        }
        if self.refuses_link(&relative) {
            return None;
        }
        strict_public_path(&self.public_root, &relative)
            .ok()
            .map(Located::PublicRoot)
    }

    fn development_php_plan(
        &self,
        script: Located,
        script_name: String,
        path_info: String,
        request_path: &RequestPath,
        router: Option<RouterPlan>,
    ) -> PhpPlan {
        let server_name = match &self.resolution {
            Resolution::DevelopmentServer { server_name, .. } => server_name.clone(),
            _ => None,
        };
        PhpPlan {
            development: Some(DevelopmentPlan {
                router,
                server_name,
                links_leave_root: self.symlinks == SymlinkPolicy::Allow,
            }),
            ..self.php_plan(ScriptPath(script), script_name, path_info, request_path)
        }
    }

    /// A file served as php's development server serves one: php's MIME
    /// table, `charset=UTF-8` on text, and no ranges, validators or encodings.
    fn development_static_plan(&self, path: Located, segments: &[String]) -> StaticPlan {
        let extension = segments
            .last()
            .and_then(|name| Path::new(name).extension())
            .and_then(OsStr::to_str)
            .unwrap_or_default();
        let mime = crate::php_mime::php_mime_type(extension).map_or_else(String::new, |mime| {
            if mime.starts_with("text/") {
                format!("{mime}; charset=UTF-8")
            } else {
                mime.to_string()
            }
        });
        let source = match path {
            Located::PublicRoot(path) => self.public_source(path),
            Located::Linked(path) => StaticSource::Linked(path),
        };
        StaticPlan {
            source,
            mime,
            encoding: None,
            range_enabled: false,
            conditional_enabled: false,
            vary_accept_encoding: false,
        }
    }

    fn resolve_front_controller(
        &self,
        entry: &Entry,
        request_path: &RequestPath,
        request: &ServeRequest,
    ) -> ServePlan {
        let segments = &request_path.segments;
        let target = match self.requested_target(segments) {
            Ok(target) => target,
            Err(refusal) => return *refusal,
        };
        for candidate in &self.try_files {
            match (candidate, &target) {
                (TryFile::Path, Some(file)) if file.is_file() => {
                    return self.file_plan(file.clone(), segments, request_path, request);
                }
                (TryFile::Directory, Some(directory)) if directory.is_dir() => {
                    return self.directory_plan(directory, request_path, request);
                }
                (TryFile::Path | TryFile::Directory, _) => {}
                (TryFile::FrontController, _) => break,
            }
        }

        ServePlan::PhpFrontController(self.php_plan(
            entry.script.clone().into(),
            entry.script_name.clone(),
            "",
            request_path,
        ))
    }

    fn resolve_script_file(&self, request_path: &RequestPath, request: &ServeRequest) -> ServePlan {
        let segments = &request_path.segments;
        match self.requested_target(segments) {
            Ok(Some(file)) if file.is_file() => {
                return self.file_plan(file, segments, request_path, request);
            }
            Ok(Some(directory)) if directory.is_dir() => {
                return self.directory_plan(&directory, request_path, request);
            }
            Ok(_) => {}
            Err(refusal) => return *refusal,
        }

        for (index, name) in segments.iter().enumerate() {
            if !has_php_extension(Path::new(name)) {
                continue;
            }

            let (script_segments, rest) = segments.split_at(index + 1);
            let script = match self.requested_target(script_segments) {
                Ok(Some(path)) if path.is_file() => path,
                Ok(_) => continue,
                Err(refusal) => return *refusal,
            };

            if let FileAccess::Denied(reason) =
                self.file_access(Path::new(script.interop_path()), script_segments)
            {
                return ServePlan::Forbidden(reason.to_string());
            }

            return ServePlan::PhpScriptFile(
                self.php_plan(
                    script.into(),
                    format!("/{}", script_segments.join("/")),
                    rest.iter()
                        .map(|name| format!("/{name}"))
                        .collect::<String>(),
                    request_path,
                ),
            );
        }

        ServePlan::NotFound
    }

    /// What `segments` lead to inside the public root, or why they are refused.
    fn requested_target(
        &self,
        segments: &[String],
    ) -> Result<Option<StrictPath<PublicRoot>>, Box<ServePlan>> {
        let Some(relative) = requested_path(segments) else {
            return Ok(None);
        };
        let target = self.strict_existing(&relative)?;
        if target.is_some() && self.refuses_link(&relative) {
            return Err(Box::new(ServePlan::Forbidden(
                "symlink path segments are denied".to_string(),
            )));
        }

        Ok(target)
    }

    fn directory_plan(
        &self,
        directory: &StrictPath<PublicRoot>,
        request_path: &RequestPath,
        request: &ServeRequest,
    ) -> ServePlan {
        let relative = segments_to_relative(&request_path.segments);
        if self.is_hidden(Path::new(directory.interop_path()), &relative) {
            return ServePlan::Forbidden(HIDDEN_PATH.to_string());
        }

        if !request_path.trailing_slash {
            return ServePlan::Redirect {
                status: 308,
                location: slash_redirect_location(request_path),
            };
        }

        self.resolve_directory_index(directory, request_path, request)
    }

    fn resolve_directory_index(
        &self,
        directory: &StrictPath<PublicRoot>,
        request_path: &RequestPath,
        request: &ServeRequest,
    ) -> ServePlan {
        for index in &self.index {
            let mut index_segments = request_path.segments.clone();
            index_segments.push(index.to_string());
            let relative = segments_to_relative(&index_segments);

            let index_path = match directory.strict_join(index) {
                Ok(path) if path.is_file() => path,
                Ok(_) => continue,
                Err(error) => {
                    if is_boundary_escape(&error) {
                        return ServePlan::Forbidden("index path escapes public root".to_string());
                    }

                    continue;
                }
            };

            if self.refuses_link(&relative) {
                return ServePlan::Forbidden("symlink path segments are denied".to_string());
            }

            return self.file_plan(index_path, &index_segments, request_path, request);
        }

        ServePlan::NotFound
    }

    fn file_plan(
        &self,
        path: StrictPath<PublicRoot>,
        segments: &[String],
        request_path: &RequestPath,
        request: &ServeRequest,
    ) -> ServePlan {
        match self.file_access(Path::new(path.interop_path()), segments) {
            FileAccess::Php => {
                return ServePlan::PhpScriptFile(self.php_plan(
                    path.into(),
                    format!("/{}", segments.join("/")),
                    "",
                    request_path,
                ));
            }
            FileAccess::Denied(reason) => return ServePlan::Forbidden(reason.to_string()),
            FileAccess::Static => {}
        }

        if !static_method_allowed(&request.method) {
            return ServePlan::MethodNotAllowed { allow: "GET, HEAD" };
        }

        let selection = self.precompressed_variant(&path, segments, &request.accept_encoding);
        let Some((selected_path, encoding)) = selection else {
            return ServePlan::NotAcceptable;
        };

        ServePlan::StaticFile(StaticPlan {
            source: self.public_source(selected_path),
            mime: mime_guess::from_path(segments_to_relative(segments))
                .first_or_octet_stream()
                .essence_str()
                .to_string(),
            encoding,
            range_enabled: self.range,
            conditional_enabled: self.conditional,
            vary_accept_encoding: !self.precompressed.is_empty(),
        })
    }

    /// The source opens the path that was checked.
    fn public_source(&self, path: StrictPath<PublicRoot>) -> StaticSource {
        StaticSource::PublicRoot {
            relative_path: self
                .below_root(Path::new(path.interop_path()))
                .to_path_buf(),
            path,
            public_dir: Arc::clone(&self.public_dir),
        }
    }

    /// `path` relative to the public root, or `path` itself when it lies outside.
    fn below_root<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(self.public_root_path()).unwrap_or(path)
    }

    /// Decides how the file at `canonical` responds to a request for `segments`. The
    /// canonical path names the file as the disk does, past links, letter case
    /// and Windows short names. The configured entry script runs wherever it is.
    fn file_access(&self, canonical: &Path, segments: &[String]) -> FileAccess {
        if self.is_entry_script(canonical) {
            return FileAccess::Php;
        }

        // Past the number of links the system follows, a path comes back with
        // links still in it.
        if canonical
            .strip_prefix(self.public_root_path())
            .is_ok_and(|relative| self.has_symlink_component(relative))
        {
            return FileAccess::Denied("path goes through too many symlinks");
        }

        if self.is_hidden(canonical, &segments_to_relative(segments)) {
            return FileAccess::Denied(HIDDEN_PATH);
        }

        if has_php_extension(canonical) {
            return FileAccess::Php;
        }

        if segments
            .last()
            .is_some_and(|name| has_php_extension(Path::new(name)))
        {
            return FileAccess::Denied("path does not lead to a PHP file");
        }

        FileAccess::Static
    }

    fn is_entry_script(&self, canonical: &Path) -> bool {
        match &self.resolution {
            Resolution::FrontController(entry) | Resolution::ScriptFile(entry) => {
                Path::new(entry.script.interop_path()) == canonical
            }
            Resolution::DevelopmentServer { .. } => false,
        }
    }

    /// Whether `canonical`, which a request reached as `requested`, has a hidden
    /// segment below the public root. The root itself may lie inside a hidden
    /// directory, and a link may lead to a name that starts with `..`, as in a
    /// mounted Kubernetes volume.
    fn is_hidden(&self, canonical: &Path, requested: &Path) -> bool {
        self.hidden_files == HiddenFiles::Deny
            && self
                .below_root(canonical)
                .components()
                .enumerate()
                .any(|(depth, segment)| {
                    let name = segment.as_os_str().as_encoded_bytes();

                    is_hidden_name(depth, name)
                        && !(name.starts_with(b"..") && self.has_symlink_component(requested))
                })
    }

    fn precompressed_variant(
        &self,
        original: &StrictPath<PublicRoot>,
        segments: &[String],
        accept_encoding: &str,
    ) -> Option<(StrictPath<PublicRoot>, Option<&'static str>)> {
        if !original.is_file() {
            return None;
        }

        let accepted = AcceptedEncodings::parse(accept_encoding);
        let mut variants = Vec::new();

        for (preference, encoding) in self.precompressed.iter().enumerate() {
            let representation = encoding_representation(*encoding);
            let quality = accepted.quality(representation.coding);
            if quality == 0 {
                continue;
            }

            let mut encoded_segments = segments.to_vec();
            let Some(last) = encoded_segments.last_mut() else {
                continue;
            };
            last.push('.');
            last.push_str(representation.suffix);

            let relative = segments_to_relative(&encoded_segments);
            let Ok(Some(path)) = self.strict_existing(&relative) else {
                continue;
            };

            if path.is_file()
                && !self.refuses_link(&relative)
                && self.file_access(Path::new(path.interop_path()), &encoded_segments)
                    == FileAccess::Static
            {
                variants.push((quality, preference, path, representation.coding));
            }
        }

        variants
            .sort_by_key(|(quality, preference, _, _)| (std::cmp::Reverse(*quality), *preference));

        if let Some((quality, _, path, name)) = variants.into_iter().next()
            && accepted.prefers_encoding(quality)
        {
            return Some((path, Some(name)));
        }

        accepted
            .identity_acceptable()
            .then(|| (original.clone(), None))
    }

    fn strict_existing(
        &self,
        relative: &Path,
    ) -> Result<Option<StrictPath<PublicRoot>>, Box<ServePlan>> {
        match strict_public_path(&self.public_root, relative) {
            Ok(path) => Ok(Some(path)),
            Err(error) if is_boundary_escape(&error) => Err(Box::new(ServePlan::Forbidden(
                format!("path escapes public root: {error}"),
            ))),
            Err(error) if is_permission_denied(&error) => Err(Box::new(ServePlan::Forbidden(
                format!("path could not be read: {error}"),
            ))),
            Err(_) => Ok(None),
        }
    }

    fn php_plan(
        &self,
        script: ScriptPath,
        script_name: String,
        path_info: impl Into<String>,
        request_path: &RequestPath,
    ) -> PhpPlan {
        PhpPlan {
            script_filename: script,
            script_name,
            path_info: path_info.into(),
            document_root: self.public_root.clone(),
            request_uri: request_path.request_uri.clone(),
            query_string: request_path.query_string.clone(),
            development: None,
        }
    }

    /// Whether links are denied and `relative` goes through one.
    fn refuses_link(&self, relative: &Path) -> bool {
        self.symlinks == SymlinkPolicy::Deny && self.has_symlink_component(relative)
    }

    fn has_symlink_component(&self, relative: &Path) -> bool {
        let mut current = self.public_root_path().to_path_buf();

        for component in relative.components() {
            match component {
                Component::CurDir => continue,
                Component::Normal(segment) => current.push(segment),
                _ => return true,
            }

            if std::fs::symlink_metadata(&current)
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                return true;
            }
        }

        false
    }
}

/// The configured front controller: inside the public root, a regular file,
/// and a PHP script.
fn validated_entry(
    project_root: &Path,
    public_root_path: &Path,
    public_root: &PathBoundary<PublicRoot>,
    config: &ResolverConfig,
) -> Result<Entry, ResolverBuildError> {
    let entry_relative = entry_relative_to_public_root(project_root, public_root_path, config)?;
    let script = strict_public_path(public_root, &entry_relative).map_err(|source| {
        ResolverBuildError::FrontControllerEscapesPublicRoot {
            front_controller: config.front_controller.clone(),
            source,
        }
    })?;

    if !script.is_file() {
        return Err(ResolverBuildError::FrontControllerNotAFile {
            front_controller: config.front_controller.clone(),
        });
    }

    if !has_php_extension(Path::new(script.interop_path())) {
        return Err(ResolverBuildError::FrontControllerNotPhp {
            front_controller: config.front_controller.clone(),
        });
    }

    // PHP sees the configured name, even when it is a link.
    let configured = resolve_project_path(project_root, &config.front_controller);
    let named = configured
        .strip_prefix(public_root_path)
        .ok()
        .filter(|path| {
            path.components()
                .all(|component| matches!(component, Component::Normal(_)))
        })
        .unwrap_or(&entry_relative);

    Ok(Entry {
        script,
        script_name: format_script_name(named),
    })
}

/// The development-server router as an absolute, existing file.
fn development_router(project_root: &Path, router: &Path) -> Result<PathBuf, ResolverBuildError> {
    resolve_project_path(project_root, router)
        .canonicalize()
        .ok()
        .filter(|path| path.is_file())
        .ok_or_else(|| ResolverBuildError::RouterScriptNotAFile {
            router_script: router.to_path_buf(),
        })
}

impl ServeRequest {
    /// Creates a request without an `Accept-Encoding` value.
    pub fn new(method: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            uri: uri.into(),
            accept_encoding: String::new(),
        }
    }

    /// Creates a `GET` request without an `Accept-Encoding` value.
    pub fn get(uri: impl Into<String>) -> Self {
        Self::new("GET", uri)
    }

    /// Sets the combined `Accept-Encoding` field value.
    pub fn accept_encoding(mut self, accept_encoding: impl Into<String>) -> Self {
        self.accept_encoding = accept_encoding.into();
        self
    }
}

fn resolve_project_path(project_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.join(path)
    }
}

fn entry_relative_to_public_root(
    project_root: &Path,
    public_root_path: &Path,
    config: &ResolverConfig,
) -> Result<PathBuf, ResolverBuildError> {
    let entry = resolve_project_path(project_root, &config.front_controller);
    let entry =
        entry
            .canonicalize()
            .map_err(|source| ResolverBuildError::FrontControllerInvalid {
                front_controller: config.front_controller.clone(),
                source,
            })?;
    let public_root = public_root_path.canonicalize().map_err(|source| {
        ResolverBuildError::PublicRootUnresolvable {
            path: public_root_path.to_path_buf(),
            source,
        }
    })?;

    entry
        .strip_prefix(&public_root)
        .map(Path::to_path_buf)
        .map_err(|_| ResolverBuildError::FrontControllerOutsidePublicRoot {
            front_controller: config.front_controller.clone(),
            public_root,
        })
}

fn strict_public_path(
    public_root: &PathBoundary<PublicRoot>,
    relative: &Path,
) -> Result<StrictPath<PublicRoot>, StrictPathError> {
    public_root.strict_join(relative)
}

/// php's `normalize_vpath`: the path percent-decoded (an invalid escape stays
/// as written), repeated slashes collapsed, `.` dropped, and `..` removing the
/// segment before it but never leaving the root; a trailing slash is kept.
fn parse_development_uri(uri: &str) -> Result<RequestPath, String> {
    let (raw_path, query_string) = uri.split_once('?').unwrap_or((uri, ""));
    let decoded = percent_decode_str(raw_path)
        .decode_utf8_lossy()
        .into_owned();
    if decoded.contains('\0') {
        return Err("request URI path contains a null byte".to_string());
    }
    #[cfg(windows)]
    let decoded = decoded.replace('\\', "/");
    let mut segments = Vec::new();
    for segment in decoded.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment.to_string()),
        }
    }
    let trailing_slash = decoded.ends_with('/') && !segments.is_empty();

    Ok(RequestPath {
        request_uri: uri.to_string(),
        query_string: query_string.to_string(),
        trailing_slash,
        segments,
    })
}

fn parse_request_uri(uri: &str) -> Result<RequestPath, String> {
    let (raw_path, query_string) = uri.split_once('?').unwrap_or((uri, ""));

    if !raw_path.starts_with('/') {
        return Err("request URI path must start with `/`".to_string());
    }

    if raw_path.contains('\\') {
        return Err("request URI path must not contain backslashes".to_string());
    }

    validate_percent_encoding(raw_path)?;

    let decoded = percent_decode_str(raw_path).decode_utf8_lossy();

    validate_decoded_path(&decoded)?;

    let segments = decoded
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    Ok(RequestPath {
        request_uri: uri.to_string(),
        query_string: query_string.to_string(),
        trailing_slash: decoded.ends_with('/'),
        segments,
    })
}

fn validate_percent_encoding(path: &str) -> Result<(), String> {
    let bytes = path.as_bytes();
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] != b'%' {
            index += 1;
            continue;
        }

        if index + 2 >= bytes.len()
            || !bytes[index + 1].is_ascii_hexdigit()
            || !bytes[index + 2].is_ascii_hexdigit()
        {
            return Err("request URI path contains malformed percent encoding".to_string());
        }

        index += 3;
    }

    Ok(())
}

fn validate_decoded_path(path: &str) -> Result<(), String> {
    if path.contains('\0') {
        return Err("request URI path contains a null byte".to_string());
    }

    if path.split('/').any(|segment| matches!(segment, "." | "..")) {
        return Err("request URI path contains traversal segments".to_string());
    }

    Ok(())
}

/// Whether `segment` is exactly one file name on this platform. Windows drops a
/// trailing dot or space when it opens a file, and reads a colon as the start of
/// a stream name, so `index.php.` and `index.php::$DATA` would open `index.php`.
fn is_file_name(segment: &str) -> bool {
    let mut components = Path::new(segment).components();
    !(cfg!(windows) && (segment.contains(':') || segment.ends_with(['.', ' '])))
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

fn static_method_allowed(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

fn has_hidden_segment(segments: &[String]) -> bool {
    segments
        .iter()
        .enumerate()
        .any(|(depth, segment)| is_hidden_name(depth, segment.as_bytes()))
}

/// RFC 8615 reserves `/.well-known/` for public files such as certificate
/// challenges.
fn is_hidden_name(depth: usize, name: &[u8]) -> bool {
    name.starts_with(b".") && !(depth == 0 && name == b".well-known")
}

/// The path a request names below the public root, or `None` when a segment
/// cannot be a file's name on this platform.
fn requested_path(segments: &[String]) -> Option<PathBuf> {
    segments
        .iter()
        .all(|segment| is_file_name(segment))
        .then(|| segments_to_relative(segments))
}

fn segments_to_relative(segments: &[String]) -> PathBuf {
    if segments.is_empty() {
        return PathBuf::from(".");
    }

    segments.iter().collect()
}

fn format_script_name(relative: &Path) -> String {
    let segments = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(segment) => Some(segment.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<Cow<'_, str>>>();

    format!("/{}", segments.join("/"))
}

fn slash_redirect_location(path: &RequestPath) -> String {
    let (raw_path, query_string) = path
        .request_uri
        .split_once('?')
        .unwrap_or((path.request_uri.as_str(), ""));
    // Browsers read a location that starts with `//` as another host.
    let raw_path = raw_path.trim_start_matches('/');

    if query_string.is_empty() {
        format!("/{raw_path}/")
    } else {
        format!("/{raw_path}/?{query_string}")
    }
}

#[derive(Debug, Default)]
struct AcceptedEncodings {
    values: Vec<(String, u16)>,
    wildcard: Option<u16>,
    identity: Option<u16>,
}

impl AcceptedEncodings {
    fn parse(header: &str) -> Self {
        let mut accepted = Self::default();

        for item in header.split(',') {
            let mut parts = item.split(';');
            let name = parts.next().map(str::trim).unwrap_or_default();
            if name.is_empty() {
                continue;
            }

            let quality = parts
                .find_map(|parameter| parse_quality(parameter.trim()))
                .unwrap_or(1000);

            match name.to_ascii_lowercase().as_str() {
                "*" => accepted.wildcard = Some(quality),
                "identity" => accepted.identity = Some(quality),
                name => accepted.values.push((name.to_string(), quality)),
            }
        }

        accepted
    }

    fn quality(&self, encoding: &str) -> u16 {
        self.values
            .iter()
            .find_map(|(name, quality)| name.eq_ignore_ascii_case(encoding).then_some(*quality))
            .or(self.wildcard)
            .unwrap_or(0)
    }

    fn identity_quality(&self) -> u16 {
        self.identity
            .or_else(|| self.wildcard.filter(|quality| *quality == 0))
            .unwrap_or(1000)
    }

    fn identity_acceptable(&self) -> bool {
        self.identity_quality() > 0
    }

    fn prefers_encoding(&self, encoding_quality: u16) -> bool {
        encoding_quality >= self.identity_quality()
    }
}

fn parse_quality(parameter: &str) -> Option<u16> {
    let (name, value) = parameter.split_once('=')?;
    if !name.trim().eq_ignore_ascii_case("q") {
        return None;
    }

    let value = value.trim();
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(0);
    }

    match whole {
        "0" => {
            let padded = format!("{fraction:0<3}");
            padded.parse().ok()
        }
        "1" if fraction.bytes().all(|byte| byte == b'0') => Some(1000),
        _ => Some(0),
    }
}

struct EncodingRepresentation {
    coding: &'static str,
    suffix: &'static str,
}

fn encoding_representation(encoding: PrecompressedEncoding) -> EncodingRepresentation {
    match encoding {
        PrecompressedEncoding::Br => EncodingRepresentation {
            coding: "br",
            suffix: "br",
        },
        PrecompressedEncoding::Gz => EncodingRepresentation {
            coding: "gzip",
            suffix: "gz",
        },
        PrecompressedEncoding::Zst => EncodingRepresentation {
            coding: "zstd",
            suffix: "zst",
        },
    }
}

fn is_permission_denied(error: &StrictPathError) -> bool {
    matches!(
        error,
        StrictPathError::PathResolutionError { source, .. }
            if source.kind() == std::io::ErrorKind::PermissionDenied
    )
}

fn is_boundary_escape(error: &StrictPathError) -> bool {
    matches!(error, StrictPathError::PathEscapesBoundary { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;

    use tempfile::TempDir;

    struct Fixture {
        _temp: TempDir,
        resolver: ServeResolver,
    }

    impl Fixture {
        fn front_controller() -> Self {
            Self::with_config(ResolverConfig::default())
        }

        fn script_file() -> Self {
            let config = ResolverConfig {
                mode: ServeMode::ScriptFile,
                ..ResolverConfig::default()
            };

            Self::with_config(config)
        }

        fn in_mode(mode: ServeMode) -> Self {
            Self::with_config(ResolverConfig {
                mode,
                ..ResolverConfig::default()
            })
        }

        fn public(&self) -> PathBuf {
            self._temp.path().join("public")
        }

        fn get(&self, uri: &str) -> ServePlan {
            self.resolver.resolve(&ServeRequest::get(uri))
        }

        fn with_config(config: ResolverConfig) -> Self {
            let temp = TempDir::new().expect("tempdir");
            let public = temp.path().join("public");

            fs::create_dir_all(public.join("assets")).expect("assets dir");
            fs::create_dir_all(public.join("docs")).expect("docs dir");
            fs::create_dir_all(public.join("foo")).expect("foo dir");
            fs::write(public.join("index.php"), "<?php echo 'front';").expect("front");
            fs::write(public.join("assets/app.css"), "body{}").expect("css");
            fs::write(public.join("assets/app.css.br"), "br").expect("br");
            fs::write(public.join("assets/app.css.gz"), "gzip").expect("gzip");
            fs::write(public.join("assets/app.css.zst"), "zstd").expect("zstd");
            fs::write(public.join("docs/index.html"), "<h1>docs</h1>").expect("docs index");
            fs::write(public.join("foo/bar.php"), "<?php echo 'bar';").expect("bar");
            fs::write(public.join("legacy.PHP"), "<?php echo 'legacy';").expect("legacy");
            fs::write(public.join(".env"), "SECRET=1").expect("env");
            fs::write(temp.path().join("outside-secret.txt"), "secret").expect("outside");

            link_file("../outside-secret.txt", &public.join("escape"));
            link_file("assets/app.css", &public.join("asset-link.css"));

            let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

            Self {
                _temp: temp,
                resolver,
            }
        }
    }

    /// Links `link` to the file `target`, a path relative to the link's directory.
    fn link_file(target: &str, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("file link");
        // Windows follows no link whose target is written with `/`.
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(target.replace('/', r"\"), link).expect("file link");
    }

    fn link_directory(target: &str, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("directory link");
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(target.replace('/', r"\"), link).expect("directory link");
    }

    const MODES: [ServeMode; 3] = [
        ServeMode::FrontController,
        ServeMode::ScriptFile,
        ServeMode::DevelopmentServer,
    ];

    fn development(router: bool) -> (TempDir, ServeResolver) {
        let temp = TempDir::new().expect("tempdir");
        let public = temp.path().join("public");
        for directory in ["assets", "docs", "foo", "empty"] {
            fs::create_dir_all(public.join(directory)).expect("directory");
        }
        fs::write(public.join("index.php"), "<?php").expect("index");
        fs::write(public.join("assets/app.css"), "body{}").expect("css");
        fs::write(public.join("docs/index.html"), "<h1>docs</h1>").expect("docs index");
        fs::write(public.join("foo/bar.php"), "<?php").expect("bar");
        fs::write(public.join("Upper.PHP"), "<?php").expect("upper");
        fs::write(public.join("noext"), "plain").expect("noext");
        fs::write(temp.path().join("router.php"), "<?php return false;").expect("router");
        let config = ResolverConfig {
            mode: ServeMode::DevelopmentServer,
            front_controller: PathBuf::from("public/no-front-controller.php"),
            router_script: router.then(|| PathBuf::from("router.php")),
            ..ResolverConfig::default()
        };
        let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");
        (temp, resolver)
    }

    fn php(plan: ServePlan) -> PhpPlan {
        let ServePlan::PhpScriptFile(plan) = plan else {
            panic!("expected a PHP plan, got {plan:?}");
        };
        plan
    }

    #[test]
    fn the_development_server_resolves_as_php_s_translate_vpath() {
        let (_temp, resolver) = development(false);
        assert!(resolver.is_development_server());

        for (uri, script_name, path_info) in [
            ("/", "/index.php", ""),
            ("/foo/bar.php/x/y", "/foo/bar.php", "/x/y"),
            ("/missing/deep", "/index.php", "/missing/deep"),
            ("/Upper.PHP", "/Upper.PHP", ""),
        ] {
            let plan = php(resolver.resolve(&ServeRequest::get(uri)));
            assert_eq!(plan.script_name, script_name, "{uri}");
            assert_eq!(plan.path_info, path_info, "{uri}");
            assert_eq!(
                plan.development,
                Some(DevelopmentPlan {
                    router: None,
                    server_name: None,
                    links_leave_root: false,
                }),
                "{uri}"
            );
        }

        for (uri, mime) in [
            ("/assets/app.css", "text/css; charset=UTF-8"),
            ("/docs/", "text/html; charset=UTF-8"),
            ("/docs", "text/html; charset=UTF-8"),
            ("/noext", ""),
        ] {
            let ServePlan::StaticFile(plan) = resolver.resolve(&ServeRequest::get(uri)) else {
                panic!("expected a static file for {uri}");
            };
            assert_eq!(plan.mime, mime, "{uri}");
            assert!(!plan.range_enabled && !plan.conditional_enabled, "{uri}");
            assert_eq!(plan.encoding, None, "{uri}");
        }

        assert_eq!(
            resolver.resolve(&ServeRequest::get("/empty/x")),
            ServePlan::NotFound
        );
        assert_eq!(
            resolver.resolve(&ServeRequest::new("DELETE", "/assets/app.css")),
            ServePlan::MethodNotAllowed {
                allow: "GET, HEAD, POST"
            }
        );
    }

    #[test]
    fn a_development_router_runs_first_with_what_it_falls_back_to() {
        let (temp, resolver) = development(true);
        let router_path = temp.path().join("router.php").canonicalize().unwrap();

        let router = |uri: &str| {
            php(resolver.resolve(&ServeRequest::get(uri)))
                .development
                .and_then(|development| development.router)
                .expect("a router plan")
        };

        let script = router("/foo/bar.php");
        assert_eq!(script.script, router_path);
        assert!(script.runs_script_on_decline() && script.target_found);

        let file = router("/assets/app.css");
        assert!(!file.runs_script_on_decline() && file.target_found);
        let RouterDecline::File(plan) = file.declined else {
            panic!("expected the file");
        };
        assert_eq!(plan.mime, "text/css; charset=UTF-8");

        // The router sees every request: a `.php` name that leads to another
        // file, a method php refuses for a file and a path the strict parser
        // would refuse.
        fs::write(temp.path().join("public/x.inc"), "<?php").expect("include");
        link_file("x.inc", &temp.path().join("public/x.php"));
        assert_eq!(router("/x.php").declined, RouterDecline::Forbidden);
        let refused = php(resolver.resolve(&ServeRequest::new("DELETE", "/assets/app.css")));
        assert_eq!(
            refused.development.unwrap().router.unwrap().declined,
            RouterDecline::MethodNotAllowed
        );
        let normalized = php(resolver.resolve(&ServeRequest::get("/x/../%2e%2e/foo/./bar.php")));
        assert_eq!(normalized.script_name, "/foo/bar.php");

        let missing = php(resolver.resolve(&ServeRequest::get("/empty/x")));
        assert_eq!(missing.script_name, "/empty/x");
        let router = missing.development.unwrap().router.unwrap();
        assert!(!router.runs_script_on_decline() && !router.target_found);
        assert_eq!(router.declined, RouterDecline::NotFound);
    }

    /// A development server whose root holds no index, with `public/storage`
    /// linked to `storage/app/public`, `public/secret.txt` linked to a file
    /// outside the root, and `public/docs/index.php` linked to a script
    /// outside it.
    fn linked_development(symlinks: SymlinkPolicy) -> (TempDir, PathBuf, ServeResolver) {
        let temp = TempDir::new().expect("tempdir");
        let public = temp.path().join("public");
        let storage = temp.path().join("storage/app/public");
        fs::create_dir_all(public.join("docs")).expect("docs");
        fs::create_dir_all(&storage).expect("storage");
        fs::write(storage.join("app.css"), "body{}").expect("css");
        fs::write(storage.join("run.php"), "<?php").expect("script");
        fs::write(temp.path().join("outside-secret.txt"), "secret").expect("outside");

        link_directory("../storage/app/public", &public.join("storage"));
        link_file("../outside-secret.txt", &public.join("secret.txt"));
        link_file(
            "../../storage/app/public/run.php",
            &public.join("docs/index.php"),
        );

        let config = ResolverConfig {
            mode: ServeMode::DevelopmentServer,
            symlinks,
            ..ResolverConfig::default()
        };
        let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");
        let public = public.canonicalize().expect("canonical public root");
        (temp, public, resolver)
    }

    fn static_path(plan: &StaticPlan) -> PathBuf {
        match &plan.source {
            StaticSource::PublicRoot { path, .. } => path.interop_path().into(),
            StaticSource::Linked(path) => path.clone(),
        }
    }

    #[test]
    fn the_development_server_follows_a_link_out_of_the_root_as_php_s_does() {
        let (_temp, public, resolver) = linked_development(SymlinkPolicy::Allow);

        for (uri, path) in [
            ("/storage/app.css", "storage/app.css"),
            ("/secret.txt", "secret.txt"),
        ] {
            let ServePlan::StaticFile(plan) = resolver.resolve(&ServeRequest::get(uri)) else {
                panic!("expected a static file for {uri}");
            };
            assert_eq!(static_path(&plan), public.join(path), "{uri}");
        }

        for (uri, path, script_name) in [
            ("/storage/run.php", "storage/run.php", "/storage/run.php"),
            ("/docs/", "docs/index.php", "/docs/index.php"),
        ] {
            let plan = php(resolver.resolve(&ServeRequest::get(uri)));
            assert_eq!(plan.script_filename.as_path(), public.join(path), "{uri}");
            assert_eq!(plan.script_name, script_name, "{uri}");
            assert!(plan.development.unwrap().links_leave_root, "{uri}");
        }

        // php's `normalize_vpath` keeps `..` inside the root.
        for uri in [
            "/../outside-secret.txt",
            "/%2e%2e/outside-secret.txt",
            "/storage/../../outside-secret.txt",
        ] {
            assert_eq!(
                resolver.resolve(&ServeRequest::get(uri)),
                ServePlan::NotFound,
                "{uri}"
            );
        }
    }

    #[test]
    fn the_development_server_keeps_links_inside_the_root_unless_links_are_allowed() {
        for symlinks in [SymlinkPolicy::DenyEscape, SymlinkPolicy::Deny] {
            let (_temp, _public, resolver) = linked_development(symlinks);
            for uri in [
                "/storage/app.css",
                "/storage/run.php",
                "/secret.txt",
                "/docs/",
            ] {
                assert_eq!(
                    resolver.resolve(&ServeRequest::get(uri)),
                    ServePlan::NotFound,
                    "{symlinks:?} {uri}"
                );
            }
        }
    }

    #[test]
    fn deny_refuses_a_link_inside_the_root_in_development_mode() {
        let (temp, _public, resolver) = linked_development(SymlinkPolicy::Deny);
        fs::write(temp.path().join("public/docs/index.html"), "<h1>docs</h1>").expect("index");
        link_directory("docs", &temp.path().join("public/inside"));

        // The linked `index.php` is passed over for the plain `index.html`.
        let ServePlan::StaticFile(plan) = resolver.resolve(&ServeRequest::get("/docs/")) else {
            panic!("expected the plain index");
        };
        assert!(static_path(&plan).ends_with("docs/index.html"));
        assert_eq!(
            resolver.resolve(&ServeRequest::get("/inside/index.html")),
            ServePlan::NotFound
        );
    }

    #[test]
    fn a_development_path_holding_a_nul_byte_is_a_bad_request() {
        let (_temp, _public, resolver) = linked_development(SymlinkPolicy::Allow);

        for uri in ["/storage/run.php/%00", "/%00/storage/run.php"] {
            assert!(
                matches!(
                    resolver.resolve(&ServeRequest::get(uri)),
                    ServePlan::BadRequest(_)
                ),
                "{uri}"
            );
        }
    }

    /// Windows drops a trailing dot or space when it opens a file, and opens a
    /// file's content by its `::$DATA` stream too.
    #[cfg(windows)]
    #[test]
    fn a_second_windows_spelling_of_a_file_is_not_a_development_path() {
        let (_temp, _public, resolver) = linked_development(SymlinkPolicy::Allow);

        for uri in [
            "/storage/run.php.",
            "/storage/run.php%20",
            "/storage/run.php::$DATA",
        ] {
            assert_eq!(
                resolver.resolve(&ServeRequest::get(uri)),
                ServePlan::NotFound,
                "{uri}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_segment_is_not_a_development_path() {
        let (_temp, _public, resolver) = linked_development(SymlinkPolicy::Allow);
        let current = std::env::current_dir().expect("current directory");
        let Some(Component::Prefix(drive)) = current.components().next() else {
            panic!("no drive in {}", current.display());
        };
        let drive = drive.as_os_str().to_str().expect("drive");
        // Joined onto the root, `C:` would start a path relative to the
        // current directory on that drive, where the crate's manifest is.
        assert_eq!(
            resolver.resolve(&ServeRequest::get(format!("/{drive}/Cargo.toml"))),
            ServePlan::NotFound
        );
    }

    // Windows renames no directory that is held open.
    #[cfg(unix)]
    #[test]
    fn the_development_router_runs_after_the_public_root_is_replaced() {
        let temp = TempDir::new().expect("tempdir");
        let public = temp.path().join("public");
        fs::create_dir_all(&public).expect("public");
        fs::write(temp.path().join("router.php"), "<?php").expect("router");
        let config = ResolverConfig {
            mode: ServeMode::DevelopmentServer,
            router_script: Some(PathBuf::from("router.php")),
            ..ResolverConfig::default()
        };
        let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");
        let root = public.canonicalize().expect("canonical root");
        fs::rename(&public, temp.path().join("moved")).expect("move the root");
        link_directory("moved", &public);

        let plan = php(resolver.resolve(&ServeRequest::get("/a/b")));

        assert_eq!(plan.script_filename.as_path(), root);
        assert_eq!(plan.script_name, "/a/b");
    }

    #[test]
    fn a_directory_is_served_only_where_try_files_asks_for_one() {
        for (try_files, served) in [
            (vec![TryFile::Path, TryFile::Directory], true),
            (vec![TryFile::Directory, TryFile::Path], true),
            (vec![TryFile::Path], false),
        ] {
            let fixture = Fixture::with_config(ResolverConfig {
                try_files,
                ..ResolverConfig::default()
            });

            assert!(matches!(
                fixture.get("/assets/app.css"),
                ServePlan::StaticFile(_)
            ));
            for uri in ["/docs/", "/docs"] {
                assert_eq!(
                    matches!(fixture.get(uri), ServePlan::PhpFrontController(_)),
                    !served,
                    "{uri}"
                );
            }
        }

        let fixture = Fixture::with_config(ResolverConfig {
            try_files: vec![TryFile::Directory],
            ..ResolverConfig::default()
        });
        assert!(matches!(
            fixture.get("/assets/app.css"),
            ServePlan::PhpFrontController(_)
        ));
    }

    #[test]
    fn a_missing_development_router_is_refused() {
        let temp = TempDir::new().expect("tempdir");
        fs::create_dir_all(temp.path().join("public")).expect("public");
        let config = ResolverConfig {
            mode: ServeMode::DevelopmentServer,
            router_script: Some(PathBuf::from("absent.php")),
            ..ResolverConfig::default()
        };
        let error = ServeResolver::new(temp.path(), &config)
            .err()
            .expect("no router");
        assert!(matches!(
            error,
            ResolverBuildError::RouterScriptNotAFile { .. }
        ));
        assert_eq!(
            error.to_string(),
            "router script `absent.php` must be an existing file"
        );
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn a_missing_public_root_is_refused() {
        let temp = TempDir::new().expect("tempdir");

        let error = ServeResolver::new(temp.path(), &ResolverConfig::default())
            .err()
            .expect("no public root");

        assert!(
            matches!(error, ResolverBuildError::PublicRootInvalid { .. }),
            "{error}"
        );
    }

    #[test]
    fn static_files_resolve_under_public_root_with_mime() {
        let fixture = Fixture::front_controller();

        let ServePlan::StaticFile(plan) = fixture
            .resolver
            .resolve(&ServeRequest::get("/assets/app.css"))
        else {
            panic!("expected static file");
        };

        assert!(static_path(&plan).ends_with("public/assets/app.css"));
        assert_eq!(plan.mime, "text/css");
        assert_eq!(plan.encoding, None);
        assert!(plan.range_enabled);
        assert!(plan.conditional_enabled);
    }

    #[test]
    fn precompressed_variants_are_selected_only_when_accepted() {
        let fixture = Fixture::front_controller();

        let ServePlan::StaticFile(plan) = fixture
            .resolver
            .resolve(&ServeRequest::get("/assets/app.css").accept_encoding("gzip, br;q=1"))
        else {
            panic!("expected static file");
        };

        assert!(static_path(&plan).ends_with("public/assets/app.css.br"));
        assert_eq!(plan.mime, "text/css");
        assert_eq!(plan.encoding, Some("br"));
    }

    #[test]
    fn standard_codings_select_storage_suffixes() {
        let fixture = Fixture::front_controller();

        for (coding, suffix) in [("gzip", "gz"), ("zstd", "zst")] {
            let request = ServeRequest::get("/assets/app.css")
                .accept_encoding(format!("{coding}, identity;q=0"));
            let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
                panic!("expected {coding} representation");
            };

            assert!(static_path(&plan).ends_with(format!("assets/app.css.{suffix}")));
            assert_eq!(plan.encoding, Some(coding));
        }
    }

    #[test]
    fn storage_suffixes_are_not_http_codings() {
        let fixture = Fixture::front_controller();

        for suffix in ["gz", "zst"] {
            let request = ServeRequest::get("/assets/app.css")
                .accept_encoding(format!("{suffix}, identity;q=0"));

            assert_eq!(fixture.resolver.resolve(&request), ServePlan::NotAcceptable);
        }
    }

    #[test]
    fn absent_encoded_variant_falls_back_to_acceptable_identity() {
        let fixture = Fixture::front_controller();
        fs::remove_file(fixture._temp.path().join("public/assets/app.css.gz"))
            .expect("remove gzip variant");
        let request = ServeRequest::get("/assets/app.css").accept_encoding("gzip");
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected identity representation");
        };

        assert_eq!(plan.encoding, None);
    }

    #[test]
    fn implicit_identity_wins_over_lower_quality_encoding() {
        let fixture = Fixture::front_controller();

        let request = ServeRequest::get("/assets/app.css").accept_encoding("gzip;q=0.9, br;q=0.4");
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected static file");
        };

        assert_eq!(plan.encoding, None);
    }

    #[test]
    fn zero_quality_and_identity_preferences_are_honored() {
        let fixture = Fixture::front_controller();

        for value in ["br;q=0", "br;q=0.5, identity;q=0.8", ""] {
            let request = ServeRequest::get("/assets/app.css").accept_encoding(value);
            let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
                panic!("expected identity static file for {value:?}");
            };

            assert_eq!(plan.encoding, None);
        }
    }

    #[test]
    fn wildcard_selects_available_encoding_and_can_exclude_identity() {
        let fixture = Fixture::front_controller();
        let request = ServeRequest::get("/assets/app.css").accept_encoding("*;q=0.7, identity;q=0");
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected encoded static file");
        };

        assert_eq!(plan.encoding, Some("br"));
        assert_eq!(
            fixture
                .resolver
                .resolve(&ServeRequest::get("/assets/app.css").accept_encoding("*;q=0")),
            ServePlan::NotAcceptable
        );
    }

    #[test]
    fn directory_without_slash_redirects_before_index_resolution() {
        let fixture = Fixture::front_controller();

        assert_eq!(
            fixture.resolver.resolve(&ServeRequest::get("/docs?x=1")),
            ServePlan::Redirect {
                status: 308,
                location: "/docs/?x=1".to_string(),
            }
        );
    }

    #[test]
    fn directory_slash_redirect_preserves_raw_request_target() {
        let fixture = Fixture::front_controller();

        assert_eq!(
            fixture.resolver.resolve(&ServeRequest::get("/do%63s?x=1")),
            ServePlan::Redirect {
                status: 308,
                location: "/do%63s/?x=1".to_string(),
            }
        );
    }

    #[test]
    fn a_directory_redirect_starts_with_one_slash() {
        let fixture = Fixture::front_controller();

        for (uri, location) in [
            ("//docs", "/docs/"),
            ("///docs?x=1", "/docs/?x=1"),
            // An encoded slash stays part of the path.
            ("/%2Fdocs", "/%2Fdocs/"),
            ("//%2Fdocs", "/%2Fdocs/"),
        ] {
            assert_eq!(
                fixture.get(uri),
                ServePlan::Redirect {
                    status: 308,
                    location: location.to_string(),
                },
                "{uri}"
            );
        }

        // Browsers read `/\` as `//`.
        for uri in ["/\\docs", "//\\docs"] {
            assert!(
                matches!(fixture.get(uri), ServePlan::BadRequest(_)),
                "{uri}"
            );
        }
    }

    #[test]
    fn directory_index_resolves_as_static_or_php_by_file_type() {
        let fixture = Fixture::front_controller();

        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&ServeRequest::get("/docs/"))
        else {
            panic!("expected directory index static file");
        };

        assert!(static_path(&plan).ends_with("public/docs/index.html"));
        assert_eq!(plan.mime, "text/html");
    }

    #[test]
    fn percent_encoded_trailing_slash_resolves_as_directory_slash() {
        let fixture = Fixture::front_controller();

        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&ServeRequest::get("/docs%2F"))
        else {
            panic!("expected encoded slash directory index");
        };

        assert!(static_path(&plan).ends_with("public/docs/index.html"));
    }

    #[test]
    fn front_controller_fallback_uses_configured_entry_and_sapi_vars() {
        let fixture = Fixture::front_controller();

        let ServePlan::PhpFrontController(plan) =
            fixture.resolver.resolve(&ServeRequest::get("/missing?x=1"))
        else {
            panic!("expected front controller");
        };

        assert!(plan.script_filename.as_path().ends_with("public/index.php"));
        assert_eq!(plan.script_name, "/index.php");
        assert_eq!(plan.path_info, "");
        assert!(Path::new(plan.document_root.interop_path()).ends_with("public"));
        assert_eq!(plan.request_uri, "/missing?x=1");
        assert_eq!(plan.query_string, "x=1");
    }

    #[test]
    fn front_controller_fallback_uses_custom_entry_instead_of_default_index() {
        let temp = TempDir::new().expect("tempdir");
        let public = temp.path().join("public");
        fs::create_dir_all(&public).expect("public dir");
        fs::write(public.join("front.php"), "<?php echo 'front';").expect("front");
        fs::write(public.join("index.php"), "<?php echo 'decoy';").expect("default index");

        let config = ResolverConfig {
            front_controller: PathBuf::from("public/front.php"),
            index: vec!["front.php".to_string(), "index.html".to_string()],
            ..ResolverConfig::default()
        };
        let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

        let ServePlan::PhpFrontController(plan) = resolver.resolve(&ServeRequest::get("/missing"))
        else {
            panic!("expected custom front controller");
        };

        assert!(plan.script_filename.as_path().ends_with("public/front.php"));
        assert_eq!(plan.script_name, "/front.php");
    }

    #[test]
    fn front_controller_fallback_preserves_encoded_request_uri() {
        let fixture = Fixture::front_controller();

        let ServePlan::PhpFrontController(plan) = fixture
            .resolver
            .resolve(&ServeRequest::get("/missing%20item?x=1"))
        else {
            panic!("expected front controller");
        };

        assert_eq!(plan.request_uri, "/missing%20item?x=1");
        assert_eq!(plan.query_string, "x=1");
    }

    #[test]
    fn front_controller_fallback_allows_non_static_methods() {
        let fixture = Fixture::front_controller();

        let ServePlan::PhpFrontController(plan) = fixture
            .resolver
            .resolve(&ServeRequest::new("POST", "/missing?x=1"))
        else {
            panic!("expected front controller");
        };

        assert!(plan.script_filename.as_path().ends_with("public/index.php"));
        assert_eq!(plan.request_uri, "/missing?x=1");
        assert_eq!(plan.query_string, "x=1");
    }

    #[test]
    fn script_file_mode_splits_php_script_and_path_info() {
        let fixture = Fixture::script_file();

        let ServePlan::PhpScriptFile(plan) = fixture
            .resolver
            .resolve(&ServeRequest::get("/foo/bar.php/updateUser?x=1"))
        else {
            panic!("expected script file");
        };

        assert!(
            plan.script_filename
                .as_path()
                .ends_with("public/foo/bar.php")
        );
        assert_eq!(plan.script_name, "/foo/bar.php");
        assert_eq!(plan.path_info, "/updateUser");
        assert_eq!(plan.query_string, "x=1");
    }

    #[test]
    fn script_file_mode_allows_non_static_methods() {
        let fixture = Fixture::script_file();

        let ServePlan::PhpScriptFile(plan) = fixture
            .resolver
            .resolve(&ServeRequest::new("POST", "/foo/bar.php/updateUser?x=1"))
        else {
            panic!("expected script file");
        };

        assert!(
            plan.script_filename
                .as_path()
                .ends_with("public/foo/bar.php")
        );
        assert_eq!(plan.script_name, "/foo/bar.php");
        assert_eq!(plan.path_info, "/updateUser");
        assert_eq!(plan.request_uri, "/foo/bar.php/updateUser?x=1");
    }

    #[test]
    fn malformed_paths_fail_before_filesystem_resolution() {
        let fixture = Fixture::front_controller();

        assert!(matches!(
            fixture.resolver.resolve(&ServeRequest::get("/%zz")),
            ServePlan::BadRequest(_)
        ));
        assert!(matches!(
            fixture
                .resolver
                .resolve(&ServeRequest::get("/%2e%2e/secret")),
            ServePlan::BadRequest(_)
        ));
        assert!(matches!(
            fixture.resolver.resolve(&ServeRequest::get("/a%00.css")),
            ServePlan::BadRequest(_)
        ));
        assert!(matches!(
            fixture.resolver.resolve(&ServeRequest::get("/foo\\bar")),
            ServePlan::BadRequest(_)
        ));
    }

    #[test]
    fn a_path_that_names_no_file_reaches_the_app() {
        let long = format!("/{}", "a".repeat(300));
        let fixture = Fixture::front_controller();
        link_file("loop.css", &fixture.public().join("loop.css"));
        for uri in [
            "/loop.css",
            "/tags/c:drive",
            "/C:/secret",
            "/search/a%5Cb",
            "/assets%5Capp.css",
            "/caf%E9",
            "/why%3F",
            "/%23top",
            &long,
        ] {
            let ServePlan::PhpFrontController(plan) = fixture.get(uri) else {
                panic!("{uri}: {:?}", fixture.get(uri));
            };
            assert_eq!(plan.request_uri, uri);
        }

        let fixture = Fixture::script_file();
        for (uri, path_info) in [
            ("/foo/bar.php/c:drive", "/c:drive"),
            ("/foo/bar.php/a%5Cb", "/a\\b"),
            ("/foo/bar.php/why%3F", "/why?"),
            ("/foo/bar.php/%23top", "/#top"),
        ] {
            assert_eq!(php(fixture.get(uri)).path_info, path_info, "{uri}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_below_an_unreadable_directory_is_forbidden() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::front_controller();
        let docs = fixture.public().join("docs");
        fs::set_permissions(&docs, fs::Permissions::from_mode(0o000)).expect("close the directory");
        // Root reads it anyway.
        let readable = docs.join("index.html").exists();
        let plan = fixture.get("/docs/index.html");
        fs::set_permissions(&docs, fs::Permissions::from_mode(0o755)).expect("open the directory");

        match plan {
            ServePlan::Forbidden(_) => {}
            ServePlan::StaticFile(_) if readable => {}
            plan => panic!("{plan:?}"),
        }
    }

    #[test]
    fn hidden_files_are_denied_by_default() {
        let fixture = Fixture::front_controller();

        assert_eq!(
            fixture.resolver.resolve(&ServeRequest::get("/.env")),
            ServePlan::Forbidden("hidden path segments are denied".to_string())
        );
    }

    #[test]
    fn only_a_first_segment_may_be_well_known() {
        for mode in [ServeMode::FrontController, ServeMode::ScriptFile] {
            let fixture = Fixture::in_mode(mode);
            let public = fixture.public();
            fs::create_dir_all(public.join(".well-known/.private")).expect("directory");
            fs::create_dir_all(public.join("docs/.well-known")).expect("directory");
            for file in [
                ".well-known/security.txt",
                ".well-known/.env",
                ".well-known/.private/key",
                "docs/.well-known/page.txt",
            ] {
                fs::write(public.join(file), "content").expect("file");
            }
            link_file("../.env", &public.join(".well-known/env.txt"));
            link_file(".well-known/security.txt", &public.join("security.txt"));

            for uri in [
                "/.well-known/security.txt",
                "/%2Ewell-known/security.txt",
                "/security.txt",
            ] {
                assert!(
                    matches!(fixture.get(uri), ServePlan::StaticFile(_)),
                    "{mode:?} {uri}"
                );
            }
            for uri in [
                "/.well-known/.env",
                "/.well-known/.private/key",
                "/.well-known/.absent",
                "/.well-known/env.txt",
                "/docs/.well-known/page.txt",
                "/.well-known%5C.env",
                "/.Well-Known/security.txt",
                "/.well-known.txt",
                "/.well-knowns/security.txt",
            ] {
                assert_eq!(
                    fixture.get(uri),
                    ServePlan::Forbidden(HIDDEN_PATH.to_string()),
                    "{mode:?} {uri}"
                );
            }
            assert!(matches!(
                fixture.get("/.well-known/../.env"),
                ServePlan::BadRequest(_)
            ));
        }

        let fixture = Fixture::front_controller();
        for uri in ["/.well-known/acme-challenge/token", "/.well-known"] {
            assert!(
                matches!(fixture.get(uri), ServePlan::PhpFrontController(_)),
                "{uri}"
            );
        }

        fs::create_dir(fixture.public().join(".git")).expect("directory");
        fs::write(fixture.public().join(".git/config"), "[core]").expect("file");
        link_directory(".git", &fixture.public().join(".well-known"));
        assert_eq!(
            fixture.get("/.well-known/config"),
            ServePlan::Forbidden(HIDDEN_PATH.to_string())
        );
    }

    #[test]
    fn php_files_run_in_any_letter_case() {
        for mode in MODES {
            let fixture = Fixture::in_mode(mode);

            let plan = php(fixture.get("/legacy.PHP"));
            assert_eq!(plan.script_name, "/legacy.PHP", "{mode:?}");
            assert!(plan.script_filename.as_path().ends_with("legacy.PHP"));

            match fixture.get("/index.PHP") {
                ServePlan::PhpScriptFile(plan) | ServePlan::PhpFrontController(plan) => assert!(
                    plan.script_filename.as_path().ends_with("public/index.php"),
                    "{mode:?} {plan:?}"
                ),
                // Where the disk tells letter case apart, no such file exists.
                ServePlan::NotFound => assert!(!fixture.public().join("index.PHP").exists()),
                plan => panic!("{mode:?} {plan:?}"),
            }
        }
    }

    #[test]
    fn path_info_follows_a_php_file_in_any_letter_case() {
        for mode in [ServeMode::ScriptFile, ServeMode::DevelopmentServer] {
            let fixture = Fixture::in_mode(mode);

            let plan = php(fixture.get("/legacy.PHP/x"));
            assert_eq!(plan.script_name, "/legacy.PHP", "{mode:?}");
            assert_eq!(plan.path_info, "/x", "{mode:?}");

            if fixture.public().join("foo/bar.PHP").exists() {
                let plan = php(fixture.get("/foo/bar.PHP/x"));
                assert!(plan.script_filename.as_path().ends_with("foo/bar.php"));
                assert_eq!(plan.path_info, "/x", "{mode:?}");
            }
        }

        // The front controller responds to a path below a script, whatever its case.
        let fixture = Fixture::front_controller();
        for uri in ["/foo/bar.php/x", "/foo/bar.PHP/x", "/legacy.PHP/x"] {
            assert!(
                matches!(fixture.get(uri), ServePlan::PhpFrontController(_)),
                "{uri}"
            );
        }
    }

    #[test]
    fn a_link_to_a_php_file_runs_it() {
        for (mode, symlinks) in [
            (ServeMode::FrontController, SymlinkPolicy::DenyEscape),
            (ServeMode::ScriptFile, SymlinkPolicy::DenyEscape),
            (ServeMode::DevelopmentServer, SymlinkPolicy::DenyEscape),
            (ServeMode::DevelopmentServer, SymlinkPolicy::Allow),
        ] {
            let fixture = Fixture::with_config(ResolverConfig {
                mode,
                symlinks,
                ..ResolverConfig::default()
            });
            link_file("index.php", &fixture.public().join("page.txt"));

            let plan = php(fixture.get("/page.txt"));
            assert_eq!(plan.script_name, "/page.txt", "{mode:?} {symlinks:?}");
        }
    }

    #[test]
    fn a_php_name_that_leads_to_another_file_is_forbidden() {
        for mode in MODES {
            let fixture = Fixture::in_mode(mode);
            fs::write(fixture.public().join("x.inc"), "<?php").expect("include");
            link_file("x.inc", &fixture.public().join("x.php"));
            link_file("x.inc", &fixture.public().join("y.PHP"));

            for uri in ["/x.php", "/y.PHP"] {
                assert!(
                    matches!(fixture.get(uri), ServePlan::Forbidden(_)),
                    "{mode:?} {uri}"
                );
            }
            assert_eq!(
                matches!(fixture.get("/x.php/info"), ServePlan::Forbidden(_)),
                mode != ServeMode::FrontController,
                "{mode:?}"
            );
        }
    }

    #[test]
    fn the_development_server_runs_a_link_by_its_requested_name_when_links_are_allowed() {
        let fixture = Fixture::with_config(ResolverConfig {
            mode: ServeMode::DevelopmentServer,
            symlinks: SymlinkPolicy::Allow,
            ..ResolverConfig::default()
        });
        fs::write(fixture.public().join("x.inc"), "<?php").expect("include");
        link_file("x.inc", &fixture.public().join("x.php"));

        assert_eq!(php(fixture.get("/x.php")).script_name, "/x.php");
    }

    #[test]
    fn a_link_to_a_hidden_file_is_hidden() {
        for mode in MODES {
            let fixture = Fixture::in_mode(mode);
            let public = fixture.public();
            fs::create_dir_all(public.join(".git/objects")).expect("hidden directory");
            fs::write(public.join(".git/config"), "[core]").expect("hidden file");
            fs::write(public.join("foo/.draft.html"), "draft").expect("hidden page");
            link_file(".env", &public.join("note.txt"));
            link_file(".draft.html", &public.join("foo/index.html"));
            link_directory(".git", &public.join("history"));

            for (uri, hidden) in [
                ("/note.txt", "/.env"),
                ("/foo/", "/foo/.draft.html"),
                ("/history/config", "/.git/config"),
            ] {
                match (fixture.get(uri), fixture.get(hidden)) {
                    // `php -S` serves hidden files, by either name.
                    (ServePlan::StaticFile(_), ServePlan::StaticFile(_)) => {
                        assert_eq!(mode, ServeMode::DevelopmentServer, "{uri}");
                    }
                    (plan, hidden) => assert_eq!(plan, hidden, "{mode:?} {uri}"),
                }
            }
            if mode != ServeMode::DevelopmentServer {
                for uri in ["/history", "/history/", "/history/objects"] {
                    assert_eq!(fixture.get(uri), fixture.get("/.git"), "{mode:?} {uri}");
                }
            }
        }

        let allowed = Fixture::with_config(ResolverConfig {
            hidden_files: HiddenFiles::Allow,
            ..ResolverConfig::default()
        });
        link_file(".env", &allowed.public().join("note.txt"));
        assert!(matches!(allowed.get("/note.txt"), ServePlan::StaticFile(_)));
    }

    #[test]
    fn a_linked_file_has_the_type_of_the_requested_name() {
        let fixture = Fixture::front_controller();
        let public = fixture.public();
        for (link, target, mime) in [
            ("site.css", "app.css.20261228", "text/css"),
            ("notes.txt", "page.html", "text/plain"),
        ] {
            fs::write(public.join(target), "content").expect("file");
            link_file(target, &public.join(link));

            let ServePlan::StaticFile(plan) = fixture.get(&format!("/{link}")) else {
                panic!("expected static file");
            };
            assert_eq!(plan.mime, mime, "{link}");
        }
    }

    /// Kubernetes mounts a ConfigMap as `env.js -> ..data/env.js`, where
    /// `..data` leads to a directory named `..2026_12_28`.
    #[test]
    fn a_link_through_a_directory_with_two_leading_dots_is_served() {
        for mode in [ServeMode::FrontController, ServeMode::ScriptFile] {
            let fixture = Fixture::in_mode(mode);
            let conf = fixture.public().join("conf");
            fs::create_dir_all(conf.join("..2026_12_28")).expect("mounted directory");
            fs::write(conf.join("..2026_12_28/env.js"), "content").expect("file");
            fs::write(conf.join("..2026_12_28/.env"), "hidden").expect("hidden file");
            link_file("..2026_12_28/env.js", &conf.join("env.js"));
            link_file("..2026_12_28/.env", &conf.join("note.txt"));

            assert!(matches!(
                fixture.get("/conf/env.js"),
                ServePlan::StaticFile(_)
            ));
            for uri in ["/conf/..2026_12_28/env.js", "/conf/note.txt"] {
                assert!(
                    matches!(fixture.get(uri), ServePlan::Forbidden(_)),
                    "{mode:?} {uri}"
                );
            }
        }
    }

    /// A volume that keeps no short names has no such file, and the request
    /// goes to the front controller.
    #[cfg(windows)]
    #[test]
    fn a_short_name_is_treated_as_the_file_it_names() {
        let fixture = Fixture::front_controller();
        let public = fixture.public();
        fs::write(public.join(".settings.local"), "hidden").expect("hidden file");
        fs::write(public.join("configuration.php"), "<?php").expect("script");
        fs::create_dir(public.join("..mounted_volume")).expect("mounted directory");
        fs::write(public.join("..mounted_volume/env.js"), "content").expect("mounted file");

        let hidden = fixture.get("/SETTIN~1.LOC");
        let mounted = fixture.get("/MOUNTE~1/env.js");
        let script = fixture.get("/CONFIG~1.PHP");

        if public.join("SETTIN~1.LOC").exists() {
            assert_eq!(hidden, fixture.get("/.settings.local"));
            assert!(public.join("MOUNTE~1").exists());
            assert_eq!(mounted, fixture.get("/.settings.local"));
            let script = php(script);
            assert!(
                script
                    .script_filename
                    .as_path()
                    .ends_with("configuration.php")
            );
        } else {
            assert!(matches!(hidden, ServePlan::PhpFrontController(_)));
            assert!(matches!(script, ServePlan::PhpFrontController(_)));
        }
    }

    /// A colon starts the name of a file's stream, such as the mark a browser
    /// leaves on a download.
    #[cfg(windows)]
    #[test]
    fn a_path_with_a_colon_names_no_file() {
        for mode in [ServeMode::FrontController, ServeMode::ScriptFile] {
            let fixture = Fixture::in_mode(mode);
            for file in ["index.php", "assets/app.css"] {
                let stream = fixture.public().join(format!("{file}:Zone.Identifier"));
                fs::write(stream, "[ZoneTransfer]").expect("stream");
            }

            for uri in [
                "/index.php:Zone.Identifier",
                "/index.php::$DATA",
                "/assets/app.css:Zone.Identifier",
                "/users/urn:x:1",
            ] {
                match (mode, fixture.get(uri)) {
                    (ServeMode::FrontController, ServePlan::PhpFrontController(plan)) => {
                        assert_eq!(plan.script_name, "/index.php", "{uri}");
                    }
                    (ServeMode::ScriptFile, ServePlan::NotFound) => {}
                    (mode, plan) => panic!("{mode:?} {uri}: {plan:?}"),
                }
            }
        }
    }

    #[test]
    fn a_file_named_only_by_the_php_extension_runs() {
        let allowed = Fixture::with_config(ResolverConfig {
            hidden_files: HiddenFiles::Allow,
            ..ResolverConfig::default()
        });
        for fixture in [allowed, Fixture::in_mode(ServeMode::DevelopmentServer)] {
            fs::write(fixture.public().join(".php"), "<?php").expect("script");

            assert_eq!(php(fixture.get("/.php")).script_name, "/.php");
        }
    }

    #[test]
    fn a_precompressed_sibling_is_sent_only_when_it_is_a_static_file() {
        let fixture = Fixture::front_controller();
        let public = fixture.public();
        fs::write(public.join("site.css"), "body{}").expect("css");
        link_file("index.php", &public.join("site.css.br"));
        link_file(".env", &public.join("site.css.gz"));

        let request = ServeRequest::get("/site.css").accept_encoding("br, gzip");
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected the file itself");
        };

        assert!(static_path(&plan).ends_with("public/site.css"));
        assert_eq!(plan.encoding, None);
    }

    #[test]
    fn a_linked_precompressed_sibling_is_not_sent_when_links_are_denied() {
        for (symlinks, encoding) in [
            (SymlinkPolicy::Deny, None),
            (SymlinkPolicy::DenyEscape, Some("br")),
        ] {
            let fixture = Fixture::with_config(ResolverConfig {
                symlinks,
                ..ResolverConfig::default()
            });
            let public = fixture.public();
            fs::write(public.join("site.css"), "body{}").expect("css");
            link_file("assets/app.css.br", &public.join("site.css.br"));

            let request = ServeRequest::get("/site.css").accept_encoding("br");
            let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
                panic!("expected static file");
            };
            assert_eq!(plan.encoding, encoding, "{symlinks:?}");
        }
    }

    #[test]
    fn the_entry_script_runs_from_a_hidden_directory() {
        for mode in [ServeMode::FrontController, ServeMode::ScriptFile] {
            let temp = TempDir::new().expect("tempdir");
            let public = temp.path().join("public");
            fs::create_dir_all(public.join(".app")).expect("hidden directory");
            for script in ["front.php", "other.php"] {
                fs::write(public.join(".app").join(script), "<?php").expect("script");
            }
            link_file(".app/front.php", &public.join("index.php"));
            link_file(".app/other.php", &public.join("other.php"));
            let config = ResolverConfig {
                mode,
                ..ResolverConfig::default()
            };
            let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");
            let get = |uri: &str| resolver.resolve(&ServeRequest::get(uri));

            for uri in ["/", "/index.php"] {
                let plan = php(get(uri));
                assert_eq!(plan.script_name, "/index.php", "{mode:?} {uri}");
                assert!(plan.script_filename.as_path().ends_with(".app/front.php"));
            }
            match (mode, get("/foo")) {
                (ServeMode::ScriptFile, _) => {
                    assert_eq!(php(get("/index.php/x")).path_info, "/x");
                }
                (_, ServePlan::PhpFrontController(plan)) => {
                    assert_eq!(plan.script_name, "/index.php");
                }
                (_, plan) => panic!("{plan:?}"),
            }
            for uri in ["/other.php", "/.app/other.php"] {
                assert!(
                    matches!(get(uri), ServePlan::Forbidden(_)),
                    "{mode:?} {uri}"
                );
            }
        }
    }

    #[test]
    fn an_entry_script_configured_from_outside_the_public_root_is_named_by_its_file() {
        let temp = TempDir::new().expect("tempdir");
        fs::create_dir_all(temp.path().join("releases/5/public")).expect("release");
        fs::write(temp.path().join("releases/5/public/index.php"), "<?php").expect("entry");
        link_directory("releases/5", &temp.path().join("current"));

        for front_controller in [
            "releases/5/public/index.php",
            "current/public/../public/index.php",
        ] {
            let config = ResolverConfig {
                public_root: PathBuf::from("current/public"),
                front_controller: PathBuf::from(front_controller),
                ..ResolverConfig::default()
            };
            let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

            let ServePlan::PhpFrontController(plan) = resolver.resolve(&ServeRequest::get("/foo"))
            else {
                panic!("expected the front controller");
            };
            assert_eq!(plan.script_name, "/index.php", "{front_controller}");
        }
    }

    #[test]
    fn an_entry_script_may_have_its_extension_in_any_letter_case() {
        let temp = TempDir::new().expect("tempdir");
        fs::create_dir(temp.path().join("public")).expect("public");
        fs::write(temp.path().join("public/index.PHP"), "<?php").expect("entry");
        let config = ResolverConfig {
            front_controller: PathBuf::from("public/index.PHP"),
            ..ResolverConfig::default()
        };
        let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

        let ServePlan::PhpFrontController(plan) = resolver.resolve(&ServeRequest::get("/foo"))
        else {
            panic!("expected the front controller");
        };
        assert_eq!(plan.script_name, "/index.PHP");
    }

    #[test]
    fn a_public_root_inside_a_hidden_directory_is_served() {
        for mode in MODES {
            let temp = TempDir::new().expect("tempdir");
            let project = temp.path().join(".releases/app");
            fs::create_dir_all(project.join("public")).expect("public");
            fs::write(project.join("public/index.php"), "<?php").expect("index");
            fs::write(project.join("public/app.css"), "body{}").expect("css");
            let config = ResolverConfig {
                mode,
                ..ResolverConfig::default()
            };
            let resolver = ServeResolver::new(&project, &config).expect("resolver");

            assert!(
                matches!(
                    resolver.resolve(&ServeRequest::get("/app.css")),
                    ServePlan::StaticFile(_)
                ),
                "{mode:?}"
            );
            php(resolver.resolve(&ServeRequest::get("/index.php")));
        }
    }

    #[test]
    fn symlink_escapes_are_forbidden_even_when_symlink_policy_allows_internal_links() {
        let config = ResolverConfig {
            symlinks: SymlinkPolicy::Allow,
            ..ResolverConfig::default()
        };
        let fixture = Fixture::with_config(config);
        let docs = fixture.public().join("docs");
        fs::remove_file(docs.join("index.html")).expect("remove the index");
        link_file("../../outside-secret.txt", &docs.join("index.html"));

        for (uri, refusal) in [
            ("/escape", "path escapes public root: "),
            ("/docs/", "index path escapes public root"),
        ] {
            match fixture.get(uri) {
                ServePlan::Forbidden(reason) => {
                    assert!(reason.starts_with(refusal), "{uri}: {reason}");
                }
                plan => panic!("{uri}: {plan:?}"),
            }
        }
    }

    #[test]
    fn deny_symlink_policy_refuses_internal_symlink_segments() {
        let config = ResolverConfig {
            symlinks: SymlinkPolicy::Deny,
            ..ResolverConfig::default()
        };
        let fixture = Fixture::with_config(config);

        assert_eq!(
            fixture
                .resolver
                .resolve(&ServeRequest::get("/asset-link.css")),
            ServePlan::Forbidden("symlink path segments are denied".to_string())
        );
    }

    #[test]
    fn unsupported_methods_are_refused_for_static_resolution() {
        let fixture = Fixture::front_controller();
        let request = ServeRequest::new("POST", "/assets/app.css");

        assert_eq!(
            fixture.resolver.resolve(&request),
            ServePlan::MethodNotAllowed { allow: "GET, HEAD" }
        );
    }
}
