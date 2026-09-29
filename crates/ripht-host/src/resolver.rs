//! Request-target resolution.
//!
//! [`ServeResolver`] maps a method, URI, and `Accept-Encoding` value onto a
//! [`ServePlan`] — static file, PHP execution, redirect, or refusal — using
//! boundary-checked paths and no response I/O.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use percent_encoding::percent_decode_str;
use strict_path::{PathBoundary, StrictPath, StrictPathError};

use crate::config::{HiddenFiles, PrecompressedEncoding, ResolverConfig, ServeMode, SymlinkPolicy};

#[derive(Clone)]
/// Resolves HTTP request targets without performing response I/O.
pub struct ServeResolver {
    public_root: PathBoundary<PublicRoot>,
    public_dir: Arc<Dir>,
    entry: StrictPath<PublicRoot>,
    entry_script_name: String,
    mode: ServeMode,
    index: Vec<String>,
    try_files: Vec<TryFileCandidate>,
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
/// Request attributes used to select a serving plan.
pub struct ServeRequest {
    /// HTTP method token.
    pub method: String,
    /// Request target, including an optional query string.
    pub uri: String,
    /// Combined `Accept-Encoding` field value, or an empty string when absent.
    pub accept_encoding: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A validated action selected for an HTTP request.
pub enum ServePlan {
    /// Serve a static representation.
    StaticFile(StaticPlan),
    /// Execute the configured PHP front controller.
    PhpFrontController(PhpPlan),
    /// Execute the PHP script identified by the request path.
    PhpScriptFile(PhpPlan),
    /// Redirect the client to a canonical request target.
    Redirect {
        /// HTTP redirect status code.
        status: u16,
        /// Redirect target.
        location: String,
    },
    /// No public resource matched the request.
    NotFound,
    /// The target exists but does not accept the request method.
    MethodNotAllowed {
        /// Value for the response `Allow` header.
        allow: &'static str,
    },
    /// No acceptable static representation is available.
    NotAcceptable,
    /// The request target is malformed.
    BadRequest(String),
    /// Host policy forbids access to the request target.
    Forbidden(String),
}

#[derive(Debug, Clone)]
/// An opaque, valid-by-construction static representation selection.
pub struct StaticPlan {
    path: StrictPath<PublicRoot>,
    public_dir: Arc<Dir>,
    relative_path: PathBuf,
    symlinks: SymlinkPolicy,
    mime: String,
    encoding: Option<&'static str>,
    range_enabled: bool,
    conditional_enabled: bool,
    vary_accept_encoding: bool,
}

impl StaticPlan {
    pub(crate) fn public_dir(&self) -> Arc<Dir> {
        Arc::clone(&self.public_dir)
    }

    pub(crate) fn relative_path(&self) -> &Path {
        &self.relative_path
    }

    pub(crate) fn symlinks(&self) -> SymlinkPolicy {
        self.symlinks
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

impl PartialEq for StaticPlan {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.relative_path == other.relative_path
            && self.symlinks == other.symlinks
            && self.mime == other.mime
            && self.encoding == other.encoding
            && self.range_enabled == other.range_enabled
            && self.conditional_enabled == other.conditional_enabled
            && self.vary_accept_encoding == other.vary_accept_encoding
    }
}

impl Eq for StaticPlan {}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Filesystem and request variables for one PHP execution.
pub struct PhpPlan {
    /// Validated script path inside the public root.
    pub script_filename: StrictPath<PublicRoot>,
    /// URI-style script name exposed to PHP.
    pub script_name: String,
    /// Trailing path information following the script name.
    pub path_info: String,
    /// Validated document-root boundary.
    pub document_root: PathBoundary<PublicRoot>,
    /// Original request target.
    pub request_uri: String,
    /// Query component without the leading question mark.
    pub query_string: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TryFileCandidate {
    Path,
    PathDirectory,
    Entry,
    Absolute(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestPath {
    request_uri: String,
    decoded_path: String,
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
    /// The entry script could not be canonicalized.
    EntryInvalid {
        /// Configured entry path.
        entry: PathBuf,
        /// Exact filesystem failure.
        source: std::io::Error,
    },
    /// The entry script resolves outside the public root.
    EntryOutsidePublicRoot {
        /// Configured entry path.
        entry: PathBuf,
        /// Canonicalized public-root path.
        public_root: PathBuf,
    },
    /// The entry script failed strict-join validation inside the public root.
    EntryEscapesPublicRoot {
        /// Configured entry path.
        entry: PathBuf,
        /// Exact boundary validation failure.
        source: StrictPathError,
    },
    /// The entry script does not resolve to a regular file.
    EntryNotAFile {
        /// Configured entry path.
        entry: PathBuf,
    },
    /// The entry script does not use the `php` extension.
    EntryNotPhp {
        /// Configured entry path.
        entry: PathBuf,
    },
    /// A configured try-files candidate is not supported.
    UnsupportedTryFile {
        /// Rejected candidate value.
        candidate: String,
    },
}

impl std::fmt::Display for ResolverBuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PublicRootInvalid { path, source } => write!(
                formatter,
                "[serve] public-root `{}` is invalid: {source}",
                path.display()
            ),
            Self::PublicRootUnresolvable { path, source } => write!(
                formatter,
                "[serve] public-root `{}` is invalid: {source}",
                path.display()
            ),
            Self::PublicRootOpen { path, source } => write!(
                formatter,
                "[serve] public-root `{}` could not be opened: {source}",
                path.display()
            ),
            Self::EntryInvalid { entry, source } => write!(
                formatter,
                "[serve] entry `{}` is invalid: {source}",
                entry.display()
            ),
            Self::EntryOutsidePublicRoot { entry, public_root } => write!(
                formatter,
                "[serve] entry `{}` must resolve inside public-root `{}`",
                entry.display(),
                public_root.display()
            ),
            Self::EntryEscapesPublicRoot { entry, source } => write!(
                formatter,
                "[serve] entry `{}` must resolve inside public-root: {source}",
                entry.display()
            ),
            Self::EntryNotAFile { entry } => write!(
                formatter,
                "[serve] entry `{}` must resolve to a PHP file inside public-root",
                entry.display()
            ),
            Self::EntryNotPhp { entry } => write!(
                formatter,
                "[serve] entry `{}` must be a PHP file",
                entry.display()
            ),
            Self::UnsupportedTryFile { candidate } => write!(
                formatter,
                "[serve] try-files candidate `{candidate}` is not supported"
            ),
        }
    }
}

impl std::error::Error for ResolverBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PublicRootInvalid { source, .. }
            | Self::EntryEscapesPublicRoot { source, .. } => Some(source),
            Self::PublicRootUnresolvable { source, .. }
            | Self::PublicRootOpen { source, .. }
            | Self::EntryInvalid { source, .. } => Some(source),
            Self::EntryOutsidePublicRoot { .. }
            | Self::EntryNotAFile { .. }
            | Self::EntryNotPhp { .. }
            | Self::UnsupportedTryFile { .. } => None,
        }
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
    /// - [`ResolverBuildError::EntryInvalid`] — the entry script could not
    ///   be canonicalized.
    /// - [`ResolverBuildError::PublicRootUnresolvable`] — the public root
    ///   could not be canonicalized.
    /// - [`ResolverBuildError::EntryOutsidePublicRoot`] — the canonical
    ///   entry path is not under the public root.
    /// - [`ResolverBuildError::EntryEscapesPublicRoot`] — strict-join
    ///   validation of the entry inside the public root failed.
    /// - [`ResolverBuildError::EntryNotAFile`] — the entry does not resolve
    ///   to a regular file.
    /// - [`ResolverBuildError::EntryNotPhp`] — the entry does not use the
    ///   `php` extension.
    /// - [`ResolverBuildError::UnsupportedTryFile`] — a `try_files`
    ///   candidate is not `{path}`, `{path}/`, `{entry}`, or `/index.php`.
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

        let entry_relative =
            entry_relative_to_public_root(project_root, &public_root_path, config)?;
        let entry = strict_public_path(&public_root, &entry_relative).map_err(|source| {
            ResolverBuildError::EntryEscapesPublicRoot {
                entry: config.entry.clone(),
                source,
            }
        })?;

        if !entry.is_file() {
            return Err(ResolverBuildError::EntryNotAFile {
                entry: config.entry.clone(),
            });
        }

        if strict_path_buf(&entry).extension().and_then(OsStr::to_str) != Some("php") {
            return Err(ResolverBuildError::EntryNotPhp {
                entry: config.entry.clone(),
            });
        }

        Ok(Self {
            public_root,
            public_dir: Arc::new(public_dir),
            entry,
            entry_script_name: format_script_name(&entry_relative),
            mode: config.mode,
            index: config.index.clone(),
            try_files: parse_try_files(&config.try_files)?,
            hidden_files: config.hidden_files,
            symlinks: config.symlinks,
            precompressed: config.precompressed.clone(),
            range: config.range,
            conditional: config.conditional,
        })
    }

    /// Selects a serving plan without opening or executing the target.
    pub fn resolve(&self, request: &ServeRequest) -> ServePlan {
        let request_path = match parse_request_uri(&request.uri) {
            Ok(path) => path,
            Err(error) => return ServePlan::BadRequest(error),
        };

        if self.hidden_files == HiddenFiles::Deny && has_hidden_segment(&request_path.segments) {
            return ServePlan::Forbidden("hidden path segments are denied".to_string());
        }

        match self.mode {
            ServeMode::FrontController => self.resolve_front_controller(&request_path, request),
            ServeMode::ScriptFile => self.resolve_script_file(&request_path, request),
        }
    }

    fn resolve_front_controller(
        &self,
        request_path: &RequestPath,
        request: &ServeRequest,
    ) -> ServePlan {
        for candidate in &self.try_files {
            match candidate {
                TryFileCandidate::Path => {
                    if let Some(plan) = self.resolve_public_candidate(
                        request_path,
                        &request_path.segments,
                        request,
                        false,
                    ) {
                        return plan;
                    }
                }
                TryFileCandidate::PathDirectory => {
                    if let Some(plan) = self.resolve_public_candidate(
                        request_path,
                        &request_path.segments,
                        request,
                        true,
                    ) {
                        return plan;
                    }
                }
                TryFileCandidate::Entry => {
                    return ServePlan::PhpFrontController(self.php_plan(
                        self.entry.clone(),
                        self.entry_script_name.clone(),
                        "",
                        request_path,
                    ));
                }
                TryFileCandidate::Absolute(path) => {
                    let segments = split_config_path(path);
                    if segments
                        .last()
                        .is_some_and(|segment| segment.ends_with(".php"))
                    {
                        let relative = segments_to_relative(&segments);
                        match self.strict_existing(&relative) {
                            Ok(Some(script)) if script.is_file() => {
                                return ServePlan::PhpFrontController(self.php_plan(
                                    script,
                                    format!("/{}", segments.join("/")),
                                    "",
                                    request_path,
                                ));
                            }
                            Ok(_) => {}
                            Err(plan) => return *plan,
                        }
                    } else if let Some(plan) =
                        self.resolve_public_candidate(request_path, &segments, request, false)
                    {
                        return plan;
                    }
                }
            }
        }

        ServePlan::PhpFrontController(self.php_plan(
            self.entry.clone(),
            self.entry_script_name.clone(),
            "",
            request_path,
        ))
    }

    fn resolve_script_file(&self, request_path: &RequestPath, request: &ServeRequest) -> ServePlan {
        if let Some(plan) =
            self.resolve_public_candidate(request_path, &request_path.segments, request, false)
        {
            return plan;
        }

        for index in 1..=request_path.segments.len() {
            let script_segments = &request_path.segments[..index];
            let Some(last) = script_segments.last() else {
                continue;
            };

            if !last.ends_with(".php") {
                continue;
            }

            let relative = segments_to_relative(script_segments);
            let script = match self.strict_existing(&relative) {
                Ok(Some(path)) if path.is_file() => path,
                Ok(_) => continue,
                Err(plan) => return *plan,
            };

            if self.symlinks == SymlinkPolicy::Deny && self.has_symlink_component(&relative) {
                return ServePlan::Forbidden("symlink path segments are denied".to_string());
            }

            let path_info = if index < request_path.segments.len() {
                format!("/{}", request_path.segments[index..].join("/"))
            } else {
                String::new()
            };

            return ServePlan::PhpScriptFile(self.php_plan(
                script,
                format!("/{}", script_segments.join("/")),
                path_info,
                request_path,
            ));
        }

        ServePlan::NotFound
    }

    fn resolve_public_candidate(
        &self,
        request_path: &RequestPath,
        segments: &[String],
        request: &ServeRequest,
        directory_form: bool,
    ) -> Option<ServePlan> {
        let relative = if directory_form {
            let mut relative = segments_to_relative(segments);
            relative.push(".");
            relative
        } else {
            segments_to_relative(segments)
        };

        let path = match self.strict_existing(&relative) {
            Ok(Some(path)) => path,
            Ok(None) => return None,
            Err(plan) => return Some(*plan),
        };

        if self.symlinks == SymlinkPolicy::Deny && self.has_symlink_component(&relative) {
            return Some(ServePlan::Forbidden(
                "symlink path segments are denied".to_string(),
            ));
        }

        if path.is_dir() {
            if !request_path.trailing_slash {
                return Some(ServePlan::Redirect {
                    status: 308,
                    location: slash_redirect_location(request_path),
                });
            }

            return Some(self.resolve_directory_index(path, segments, request_path, request));
        }

        if path.is_file() {
            return Some(self.file_plan(path, segments, request_path, request));
        }

        None
    }

    fn resolve_directory_index(
        &self,
        directory: StrictPath<PublicRoot>,
        directory_segments: &[String],
        request_path: &RequestPath,
        request: &ServeRequest,
    ) -> ServePlan {
        for index in &self.index {
            let mut index_segments = directory_segments.to_vec();
            index_segments.push(index.to_string());
            let relative = segments_to_relative(&index_segments);

            let index_path = match directory.strict_join(index) {
                Ok(path) if path.is_file() => path,
                Ok(_) => continue,
                Err(error) => {
                    if is_boundary_escape(&error) {
                        return ServePlan::Forbidden("index path escapes public-root".to_string());
                    }

                    continue;
                }
            };

            if self.symlinks == SymlinkPolicy::Deny && self.has_symlink_component(&relative) {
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
        if segments
            .last()
            .is_some_and(|segment| segment.ends_with(".php"))
        {
            return ServePlan::PhpScriptFile(self.php_plan(
                path,
                format!("/{}", segments.join("/")),
                "",
                request_path,
            ));
        }

        if !static_method_allowed(&request.method) {
            return ServePlan::MethodNotAllowed { allow: "GET, HEAD" };
        }

        let selection = self.precompressed_variant(&path, segments, &request.accept_encoding);
        let Some((selected_path, relative_path, encoding)) = selection else {
            return ServePlan::NotAcceptable;
        };

        ServePlan::StaticFile(StaticPlan {
            path: selected_path,
            public_dir: Arc::clone(&self.public_dir),
            relative_path,
            symlinks: self.symlinks,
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

    fn precompressed_variant(
        &self,
        original: &StrictPath<PublicRoot>,
        segments: &[String],
        accept_encoding: &str,
    ) -> Option<(StrictPath<PublicRoot>, PathBuf, Option<&'static str>)> {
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

            if path.is_file() {
                variants.push((quality, preference, path, relative, representation.coding));
            }
        }

        variants.sort_by_key(|(quality, preference, _, _, _)| {
            (std::cmp::Reverse(*quality), *preference)
        });

        if let Some((quality, _, path, relative, name)) = variants.into_iter().next()
            && accepted.prefers_encoding(quality)
        {
            return Some((path, relative, Some(name)));
        }

        accepted
            .identity_acceptable()
            .then(|| (original.clone(), segments_to_relative(segments), None))
    }

    fn strict_existing(
        &self,
        relative: &Path,
    ) -> Result<Option<StrictPath<PublicRoot>>, Box<ServePlan>> {
        match strict_public_path(&self.public_root, relative) {
            Ok(path) => Ok(Some(path)),
            Err(error) if is_missing_path(&error) => Ok(None),
            Err(error) if is_boundary_escape(&error) => Err(Box::new(ServePlan::Forbidden(
                format!("path escapes public-root: {error}"),
            ))),
            Err(error) => Err(Box::new(ServePlan::BadRequest(format!(
                "path could not be resolved: {error}"
            )))),
        }
    }

    fn php_plan(
        &self,
        script: StrictPath<PublicRoot>,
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
        }
    }

    fn has_symlink_component(&self, relative: &Path) -> bool {
        let mut current = boundary_path_buf(&self.public_root);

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
    pub fn with_accept_encoding(mut self, accept_encoding: impl Into<String>) -> Self {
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

fn boundary_path_buf(boundary: &PathBoundary<PublicRoot>) -> PathBuf {
    boundary
        .clone()
        .into_strictpath()
        .expect("validated boundary converts to strict path")
        .unstrict()
}

fn strict_path_buf(path: &StrictPath<PublicRoot>) -> PathBuf {
    path.clone().unstrict()
}

fn entry_relative_to_public_root(
    project_root: &Path,
    public_root_path: &Path,
    config: &ResolverConfig,
) -> Result<PathBuf, ResolverBuildError> {
    let entry = resolve_project_path(project_root, &config.entry);
    let entry = entry
        .canonicalize()
        .map_err(|source| ResolverBuildError::EntryInvalid {
            entry: config.entry.clone(),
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
        .map_err(|_| ResolverBuildError::EntryOutsidePublicRoot {
            entry: config.entry.clone(),
            public_root,
        })
}

fn strict_public_path(
    public_root: &PathBoundary<PublicRoot>,
    relative: &Path,
) -> Result<StrictPath<PublicRoot>, StrictPathError> {
    public_root.strict_join(relative)
}

fn parse_try_files(raw: &[String]) -> Result<Vec<TryFileCandidate>, ResolverBuildError> {
    raw.iter()
        .map(|candidate| match candidate.as_str() {
            "{path}" => Ok(TryFileCandidate::Path),
            "{path}/" => Ok(TryFileCandidate::PathDirectory),
            "{entry}" => Ok(TryFileCandidate::Entry),
            "/index.php" => Ok(TryFileCandidate::Absolute("index.php")),
            other => Err(ResolverBuildError::UnsupportedTryFile {
                candidate: other.to_string(),
            }),
        })
        .collect()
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

    let decoded = percent_decode_str(raw_path)
        .decode_utf8()
        .map_err(|_| "request URI path must be valid UTF-8 after percent decoding".to_string())?;

    validate_decoded_path(&decoded)?;

    let segments = decoded
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    let decoded_path = decoded.into_owned();
    let trailing_slash = decoded_path.ends_with('/');

    Ok(RequestPath {
        request_uri: uri.to_string(),
        decoded_path,
        query_string: query_string.to_string(),
        trailing_slash,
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

    if path.contains('\\') {
        return Err("request URI path must not contain backslashes".to_string());
    }

    for segment in path.split('/').filter(|segment| !segment.is_empty()) {
        if segment == "." || segment == ".." {
            return Err("request URI path contains traversal segments".to_string());
        }

        if is_windows_drive_segment(segment) {
            return Err("request URI path contains a Windows drive prefix".to_string());
        }
    }

    Ok(())
}

fn is_windows_drive_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();

    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn static_method_allowed(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

fn has_hidden_segment(segments: &[String]) -> bool {
    segments
        .iter()
        .any(|segment| segment.starts_with('.') && segment != "." && segment != "..")
}

fn segments_to_relative(segments: &[String]) -> PathBuf {
    if segments.is_empty() {
        return PathBuf::from(".");
    }

    segments.iter().collect()
}

fn split_config_path(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .map(ToString::to_string)
        .collect()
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

    if query_string.is_empty() {
        format!("{raw_path}/")
    } else {
        format!("{raw_path}/?{query_string}")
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

fn is_missing_path(error: &StrictPathError) -> bool {
    match error {
        StrictPathError::InvalidRestriction { .. }
        | StrictPathError::PathEscapesBoundary { .. } => false,
        StrictPathError::PathResolutionError { source, .. } => {
            source.kind() == std::io::ErrorKind::NotFound
        }
    }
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
            fs::write(public.join(".env"), "SECRET=1").expect("env");
            fs::write(temp.path().join("outside-secret.txt"), "secret").expect("outside");

            #[cfg(unix)]
            std::os::unix::fs::symlink("../outside-secret.txt", public.join("escape"))
                .expect("escape symlink");

            #[cfg(unix)]
            std::os::unix::fs::symlink("assets/app.css", public.join("asset-link.css"))
                .expect("asset symlink");

            #[cfg(windows)]
            std::os::windows::fs::symlink_file("../outside-secret.txt", public.join("escape"))
                .expect("escape symlink");

            #[cfg(windows)]
            std::os::windows::fs::symlink_file("assets/app.css", public.join("asset-link.css"))
                .expect("asset symlink");

            let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

            Self {
                _temp: temp,
                resolver,
            }
        }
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

        assert!(strict_path_buf(&plan.path).ends_with("public/assets/app.css"));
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
            .resolve(&ServeRequest::get("/assets/app.css").with_accept_encoding("gzip, br;q=1"))
        else {
            panic!("expected static file");
        };

        assert!(strict_path_buf(&plan.path).ends_with("public/assets/app.css.br"));
        assert_eq!(plan.mime, "text/css");
        assert_eq!(plan.encoding, Some("br"));
    }

    #[test]
    fn standard_codings_select_storage_suffixes() {
        let fixture = Fixture::front_controller();

        for (coding, suffix) in [("gzip", "gz"), ("zstd", "zst")] {
            let request = ServeRequest::get("/assets/app.css")
                .with_accept_encoding(format!("{coding}, identity;q=0"));
            let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
                panic!("expected {coding} representation");
            };

            assert!(strict_path_buf(&plan.path).ends_with(format!("assets/app.css.{suffix}")));
            assert_eq!(plan.encoding, Some(coding));
        }
    }

    #[test]
    fn storage_suffixes_are_not_http_codings() {
        let fixture = Fixture::front_controller();

        for suffix in ["gz", "zst"] {
            let request = ServeRequest::get("/assets/app.css")
                .with_accept_encoding(format!("{suffix}, identity;q=0"));

            assert_eq!(fixture.resolver.resolve(&request), ServePlan::NotAcceptable);
        }
    }

    #[test]
    fn absent_encoded_variant_falls_back_to_acceptable_identity() {
        let fixture = Fixture::front_controller();
        fs::remove_file(fixture._temp.path().join("public/assets/app.css.gz"))
            .expect("remove gzip variant");
        let request = ServeRequest::get("/assets/app.css").with_accept_encoding("gzip");
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected identity representation");
        };

        assert_eq!(plan.encoding, None);
    }

    #[test]
    fn implicit_identity_wins_over_lower_quality_encoding() {
        let fixture = Fixture::front_controller();

        let request =
            ServeRequest::get("/assets/app.css").with_accept_encoding("gzip;q=0.9, br;q=0.4");
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected static file");
        };

        assert_eq!(plan.encoding, None);
    }

    #[test]
    fn zero_quality_and_identity_preferences_are_honored() {
        let fixture = Fixture::front_controller();

        for value in ["br;q=0", "br;q=0.5, identity;q=0.8", ""] {
            let request = ServeRequest::get("/assets/app.css").with_accept_encoding(value);
            let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
                panic!("expected identity static file for {value:?}");
            };

            assert_eq!(plan.encoding, None);
        }
    }

    #[test]
    fn wildcard_selects_available_encoding_and_can_exclude_identity() {
        let fixture = Fixture::front_controller();
        let request =
            ServeRequest::get("/assets/app.css").with_accept_encoding("*;q=0.7, identity;q=0");
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected encoded static file");
        };

        assert_eq!(plan.encoding, Some("br"));
        assert_eq!(
            fixture
                .resolver
                .resolve(&ServeRequest::get("/assets/app.css").with_accept_encoding("*;q=0")),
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
    fn directory_index_resolves_as_static_or_php_by_file_type() {
        let fixture = Fixture::front_controller();

        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&ServeRequest::get("/docs/"))
        else {
            panic!("expected directory index static file");
        };

        assert!(strict_path_buf(&plan.path).ends_with("public/docs/index.html"));
        assert_eq!(plan.mime, "text/html");
    }

    #[test]
    fn percent_encoded_trailing_slash_resolves_as_directory_slash() {
        let fixture = Fixture::front_controller();

        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&ServeRequest::get("/docs%2F"))
        else {
            panic!("expected encoded slash directory index");
        };

        assert!(strict_path_buf(&plan.path).ends_with("public/docs/index.html"));
    }

    #[test]
    fn front_controller_fallback_uses_configured_entry_and_sapi_vars() {
        let fixture = Fixture::front_controller();

        let ServePlan::PhpFrontController(plan) =
            fixture.resolver.resolve(&ServeRequest::get("/missing?x=1"))
        else {
            panic!("expected front controller");
        };

        assert!(strict_path_buf(&plan.script_filename).ends_with("public/index.php"));
        assert_eq!(plan.script_name, "/index.php");
        assert_eq!(plan.path_info, "");
        assert!(boundary_path_buf(&plan.document_root).ends_with("public"));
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
            entry: PathBuf::from("public/front.php"),
            index: vec!["front.php".to_string(), "index.html".to_string()],
            ..ResolverConfig::default()
        };
        let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

        let ServePlan::PhpFrontController(plan) = resolver.resolve(&ServeRequest::get("/missing"))
        else {
            panic!("expected custom front controller");
        };

        assert!(strict_path_buf(&plan.script_filename).ends_with("public/front.php"));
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

        assert!(strict_path_buf(&plan.script_filename).ends_with("public/index.php"));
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

        assert!(strict_path_buf(&plan.script_filename).ends_with("public/foo/bar.php"));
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

        assert!(strict_path_buf(&plan.script_filename).ends_with("public/foo/bar.php"));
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
            fixture.resolver.resolve(&ServeRequest::get("/C:/secret")),
            ServePlan::BadRequest(_)
        ));
        assert!(matches!(
            fixture.resolver.resolve(&ServeRequest::get("/foo\\bar")),
            ServePlan::BadRequest(_)
        ));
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
    fn symlink_escapes_are_forbidden_even_when_symlink_policy_allows_internal_links() {
        let config = ResolverConfig {
            symlinks: SymlinkPolicy::Allow,
            ..ResolverConfig::default()
        };
        let fixture = Fixture::with_config(config);

        assert!(matches!(
            fixture.resolver.resolve(&ServeRequest::get("/escape")),
            ServePlan::Forbidden(_)
        ));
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
