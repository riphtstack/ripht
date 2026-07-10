use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use percent_encoding::percent_decode_str;
use strict_path::{PathBoundary, StrictPath, StrictPathError};

use crate::config::{HiddenFiles, PrecompressedEncoding, ResolverConfig, ServeMode, SymlinkPolicy};

#[derive(Clone)]
pub struct ServeResolver {
    public_root: PathBoundary<PublicRoot>,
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
pub struct PublicRoot;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeRequest {
    pub method: String,
    pub uri: String,
    pub accept_encoding: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServePlan {
    StaticFile(StaticPlan),
    PhpFrontController(PhpPlan),
    PhpScriptFile(PhpPlan),
    Redirect { status: u16, location: String },
    NotFound,
    MethodNotAllowed { allow: &'static str },
    BadRequest(String),
    Forbidden(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticPlan {
    pub path: StrictPath<PublicRoot>,
    pub request_path: String,
    pub mime: String,
    pub encoding: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub range_enabled: bool,
    pub conditional_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpPlan {
    pub script_filename: StrictPath<PublicRoot>,
    pub script_name: String,
    pub path_info: String,
    pub document_root: PathBoundary<PublicRoot>,
    pub request_uri: String,
    pub query_string: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TryFileCandidate {
    Path,
    PathDirectory,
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

impl ServeResolver {
    pub fn new(project_root: &Path, config: &ResolverConfig) -> Result<Self, String> {
        let public_root_path = resolve_project_path(project_root, &config.public_root);
        let public_root =
            PathBoundary::<PublicRoot>::try_new(&public_root_path).map_err(|error| {
                format!(
                    "[serve] public-root `{}` is invalid: {error}",
                    public_root_path.display()
                )
            })?;

        let entry_relative =
            entry_relative_to_public_root(project_root, &public_root_path, config)?;
        let entry = strict_public_path(&public_root, &entry_relative).map_err(|error| {
            format!(
                "[serve] entry `{}` must resolve inside public-root: {error}",
                config.entry.display()
            )
        })?;

        if !entry.is_file() {
            return Err(format!(
                "[serve] entry `{}` must resolve to a PHP file inside public-root",
                config.entry.display()
            ));
        }

        if strict_path_buf(&entry).extension().and_then(OsStr::to_str) != Some("php") {
            return Err(format!(
                "[serve] entry `{}` must be a PHP file",
                config.entry.display()
            ));
        }

        Ok(Self {
            public_root,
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

        let accepted = accepted_encodings(&request.accept_encoding);
        let (selected_path, encoding) = self
            .precompressed_variant(&path, segments, &accepted)
            .unwrap_or((path, None));

        let metadata = selected_path.metadata().ok();
        ServePlan::StaticFile(StaticPlan {
            path: selected_path,
            request_path: request_path.decoded_path.clone(),
            mime: mime_guess::from_path(segments_to_relative(segments))
                .first_or_octet_stream()
                .essence_str()
                .to_string(),
            encoding,
            etag: metadata.as_ref().map(etag),
            last_modified: metadata.as_ref().and_then(last_modified),
            range_enabled: self.range,
            conditional_enabled: self.conditional,
        })
    }

    fn precompressed_variant(
        &self,
        original: &StrictPath<PublicRoot>,
        segments: &[String],
        accepted: &BTreeSet<String>,
    ) -> Option<(StrictPath<PublicRoot>, Option<String>)> {
        if !original.is_file() {
            return None;
        }

        for encoding in &self.precompressed {
            let name = encoding_name(*encoding);
            if !accepted.contains(name) {
                continue;
            }

            let mut encoded_segments = segments.to_vec();
            let Some(last) = encoded_segments.last_mut() else {
                continue;
            };
            last.push('.');
            last.push_str(name);

            let relative = segments_to_relative(&encoded_segments);
            let Ok(Some(path)) = self.strict_existing(&relative) else {
                continue;
            };

            if path.is_file() {
                return Some((path, Some(name.to_string())));
            }
        }

        None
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
    pub fn new(method: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            uri: uri.into(),
            accept_encoding: String::new(),
        }
    }

    pub fn get(uri: impl Into<String>) -> Self {
        Self::new("GET", uri)
    }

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
) -> Result<PathBuf, String> {
    let entry = resolve_project_path(project_root, &config.entry);
    let entry = entry.canonicalize().map_err(|error| {
        format!(
            "[serve] entry `{}` is invalid: {error}",
            config.entry.display()
        )
    })?;
    let public_root = public_root_path.canonicalize().map_err(|error| {
        format!(
            "[serve] public-root `{}` is invalid: {error}",
            public_root_path.display()
        )
    })?;

    entry
        .strip_prefix(&public_root)
        .map(Path::to_path_buf)
        .map_err(|_| {
            format!(
                "[serve] entry `{}` must resolve inside public-root `{}`",
                config.entry.display(),
                public_root.display()
            )
        })
}

fn strict_public_path(
    public_root: &PathBoundary<PublicRoot>,
    relative: &Path,
) -> Result<StrictPath<PublicRoot>, StrictPathError> {
    public_root.strict_join(relative)
}

fn parse_try_files(raw: &[String]) -> Result<Vec<TryFileCandidate>, String> {
    raw.iter()
        .map(|candidate| match candidate.as_str() {
            "{path}" => Ok(TryFileCandidate::Path),
            "{path}/" => Ok(TryFileCandidate::PathDirectory),
            "/index.php" => Ok(TryFileCandidate::Absolute("index.php")),
            other => Err(format!(
                "[serve] try-files candidate `{other}` is not supported"
            )),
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
    if path.query_string.is_empty() {
        format!("{}/", path.decoded_path)
    } else {
        format!("{}/?{}", path.decoded_path, path.query_string)
    }
}

fn accepted_encodings(header: &str) -> BTreeSet<String> {
    header
        .split(',')
        .filter_map(|part| part.split(';').next())
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn encoding_name(encoding: PrecompressedEncoding) -> &'static str {
    match encoding {
        PrecompressedEncoding::Br => "br",
        PrecompressedEncoding::Gz => "gz",
        PrecompressedEncoding::Zst => "zst",
    }
}

fn etag(metadata: &Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());

    format!("W/\"{:x}-{:x}\"", metadata.len(), modified)
}

fn last_modified(metadata: &Metadata) -> Option<String> {
    metadata.modified().ok().map(httpdate::fmt_http_date)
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
    fn static_files_resolve_under_public_root_with_mime_and_metadata() {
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
        assert!(plan.etag.is_some());
        assert!(plan.last_modified.is_some());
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
        assert_eq!(plan.encoding.as_deref(), Some("br"));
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
