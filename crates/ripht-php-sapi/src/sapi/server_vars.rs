use std::borrow::Cow;
use std::ffi::CString;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ExecutionError;

/// `path` as the bytes PHP takes for a file name: the operating system's own
/// bytes on Unix, which need not be UTF-8; elsewhere its UTF-8 spelling, with
/// anything unrepresentable replaced.
pub(crate) fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        path.as_os_str()
            .as_bytes()
            .to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy()
            .into_owned()
            .into_bytes()
    }
}

/// The path a file name from PHP spells; the inverse of [`path_bytes`].
pub(crate) fn path_from_bytes(bytes: &[u8]) -> Cow<'_, Path> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        Cow::Borrowed(Path::new(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        match String::from_utf8_lossy(bytes) {
            Cow::Borrowed(path) => Cow::Borrowed(Path::new(path)),
            Cow::Owned(path) => Cow::Owned(path.into()),
        }
    }
}

/// CGI/1.1 compliant server variables for PHP request execution.
///
/// Values are bytes, as PHP's are: a file name need not be UTF-8.
///
/// Implements meta-variable semantics per [RFC 3875 §4.1](https://datatracker.ietf.org/doc/html/rfc3875#section-4.1).
#[derive(Debug, Clone, Default)]
pub struct ServerVars {
    cookie: Option<Vec<u8>>,
    vars: Vec<(String, Vec<u8>)>,
    cli_argv: Option<Vec<Vec<u8>>>,
    cli: bool,
    content_type: Option<Vec<u8>>,
    query_string: Option<Vec<u8>>,
    request_method: Option<Vec<u8>>,
}

impl ServerVars {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            vars: Vec::with_capacity(cap),
            ..Default::default()
        }
    }

    pub fn set(
        &mut self,
        key: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> &mut Self {
        let key = key.into();
        let value = value.into();
        self.track_special(&key, &value);
        self.vars.push((key, value));
        self
    }

    pub fn extend<I, K, V>(&mut self, iter: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: AsRef<[u8]>,
    {
        for (k, v) in iter {
            self.set(k, v.as_ref());
        }
        self
    }

    fn track_special(&mut self, key: &str, value: &[u8]) {
        match key {
            "HTTP_COOKIE" => self.cookie = Some(value.to_vec()),
            "CONTENT_TYPE" => self.content_type = Some(value.to_vec()),
            "QUERY_STRING" => self.query_string = Some(value.to_vec()),
            "REQUEST_METHOD" => self.request_method = Some(value.to_vec()),
            _ => {}
        }
    }

    /// Drops every `$_SERVER` entry named `key`. What the request itself
    /// reads, such as the query string PHP parses into `$_GET`, stays.
    pub fn remove(&mut self, key: &str) -> &mut Self {
        self.vars
            .retain(|(name, _)| name != key);
        self
    }

    pub fn len(&self) -> usize {
        self.vars.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, Vec<u8>)> {
        self.vars.iter()
    }

    #[cfg(test)]
    pub fn into_vec(self) -> Vec<(String, Vec<u8>)> {
        self.vars
    }

    pub fn request_method(&mut self, method: &str) -> &mut Self {
        self.set("REQUEST_METHOD", method)
    }

    pub fn request_uri(&mut self, uri: &str) -> &mut Self {
        self.set("REQUEST_URI", uri)
    }

    pub fn query_string(&mut self, qs: &str) -> &mut Self {
        self.set("QUERY_STRING", qs)
    }

    pub fn request_time(&mut self) -> &mut Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();

        self.set("REQUEST_TIME", now.as_secs().to_string())
            .set("REQUEST_TIME_FLOAT", now.as_secs_f64().to_string())
    }

    pub fn script_filename(&mut self, path: &Path) -> &mut Self {
        self.set("SCRIPT_FILENAME", path_bytes(path))
    }

    pub fn script_name(&mut self, name: &str) -> &mut Self {
        self.set("SCRIPT_NAME", name)
            .set("PHP_SELF", name)
    }

    pub fn document_root(&mut self, path: &Path) -> &mut Self {
        self.set("DOCUMENT_ROOT", path_bytes(path))
    }

    /// The script variables php-cli registers, in its order
    /// (`sapi_cli_register_variables`): `self_name` as `PHP_SELF` and
    /// `SCRIPT_NAME`, `filename` as `SCRIPT_FILENAME` and `PATH_TRANSLATED`,
    /// and an empty `DOCUMENT_ROOT`, each byte for byte. PHP adds
    /// `REQUEST_TIME_FLOAT` and `REQUEST_TIME` after them.
    pub fn cli_script(
        &mut self,
        self_name: impl Into<Vec<u8>>,
        filename: impl Into<Vec<u8>>,
    ) -> &mut Self {
        let self_name = self_name.into();
        let filename = filename.into();

        self.set("PHP_SELF", self_name.clone())
            .set("SCRIPT_NAME", self_name)
            .set("SCRIPT_FILENAME", filename.clone())
            .set("PATH_TRANSLATED", filename)
            .set("DOCUMENT_ROOT", "")
    }

    pub fn path_info(
        &mut self,
        path_info: &str,
        document_root: &Path,
    ) -> &mut Self {
        self.set("PATH_INFO", path_info);
        let mut translated = path_bytes(document_root);
        translated.extend_from_slice(path_info.as_bytes());
        self.set("PATH_TRANSLATED", translated)
    }

    /// Sets `SERVER_NAME` meta-variable.
    ///
    /// Per [RFC 3875 §4.1.14](https://datatracker.ietf.org/doc/html/rfc3875#section-4.1.14).
    pub fn server_name(&mut self, name: &str) -> &mut Self {
        self.set("SERVER_NAME", name)
    }

    pub fn server_port(&mut self, port: u16) -> &mut Self {
        self.set("SERVER_PORT", port.to_string())
    }

    pub fn server_addr(&mut self, addr: &str) -> &mut Self {
        self.set("SERVER_ADDR", addr)
    }

    /// Sets `SERVER_PROTOCOL` meta-variable.
    ///
    /// Per [RFC 3875 §4.1.16](https://datatracker.ietf.org/doc/html/rfc3875#section-4.1.16),
    /// format is `protocol/version` (e.g., `HTTP/1.1`).
    pub fn server_protocol(&mut self, proto: &str) -> &mut Self {
        self.set("SERVER_PROTOCOL", proto)
    }

    /// Sets `GATEWAY_INTERFACE` meta-variable.
    ///
    /// Per [RFC 3875 §4.1.4](https://datatracker.ietf.org/doc/html/rfc3875#section-4.1.4),
    /// this identifies the CGI specification version (e.g., `CGI/1.1`).
    pub fn gateway_interface(&mut self, gi: &str) -> &mut Self {
        self.set("GATEWAY_INTERFACE", gi)
    }

    pub fn remote_addr(&mut self, addr: &str) -> &mut Self {
        self.set("REMOTE_ADDR", addr)
    }

    pub fn remote_port(&mut self, port: u16) -> &mut Self {
        self.set("REMOTE_PORT", port.to_string())
    }

    pub fn https(&mut self, enabled: bool) -> &mut Self {
        if enabled {
            self.set("HTTPS", "on")
                .set("REQUEST_SCHEME", "https")
        } else {
            self.set("REQUEST_SCHEME", "http")
        }
    }

    pub fn http_header(&mut self, name: &str, value: &str) -> &mut Self {
        let upper = name
            .to_uppercase()
            .replace('-', "_");

        match upper.as_str() {
            "CONTENT_TYPE" => self.set("CONTENT_TYPE", value),
            "CONTENT_LENGTH" => self.set("CONTENT_LENGTH", value),
            _ => self.set(format!("HTTP_{}", upper), value),
        }
    }

    pub fn content_type(&mut self, ct: &str) -> &mut Self {
        self.set("CONTENT_TYPE", ct)
    }

    pub fn content_length(&mut self, len: usize) -> &mut Self {
        self.set("CONTENT_LENGTH", len.to_string())
    }

    pub fn cookies(&mut self, cookie_str: &str) -> &mut Self {
        self.set("HTTP_COOKIE", cookie_str)
    }

    /// Sets the CLI argument vector.
    ///
    /// Takes bytes rather than `String` because an operating system argument is
    /// a byte string: PHP hands `$argv` entries straight through, and a caller
    /// that has to spell them as UTF-8 first has already lost anything that was
    /// not. `&str` and `String` also satisfy the bound.
    pub fn cli_argv<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Vec<u8>>,
    {
        self.cli_argv = Some(
            args.into_iter()
                .map(Into::into)
                .collect(),
        );
        self
    }

    /// Creates server variables with CGI/1.1 web defaults.
    ///
    /// Sets:
    /// - `GATEWAY_INTERFACE` to `CGI/1.1` per [RFC 3875 §4.1.4](https://datatracker.ietf.org/doc/html/rfc3875#section-4.1.4)
    /// - `REQUEST_TIME` and `REQUEST_TIME_FLOAT`
    pub fn web_defaults() -> Self {
        let mut vars = Self::with_capacity(24);

        // RFC 3875 §4.1.4: GATEWAY_INTERFACE
        // "The GATEWAY_INTERFACE variable MUST be set to the dialect of CGI
        // being used by the server to communicate with the script."
        vars.gateway_interface("CGI/1.1")
            .request_time();

        vars
    }

    /// Variables for a php-cli request: the environment comes first, then the
    /// script variables ([`cli_script`](Self::cli_script)).
    pub fn cli_defaults() -> Self {
        let mut vars = Self::with_capacity(12);
        vars.cli = true;
        vars
    }

    #[cfg(test)]
    pub fn get_content_type(&self) -> Option<&[u8]> {
        self.content_type.as_deref()
    }

    #[cfg(test)]
    pub fn get_query_string(&self) -> Option<&[u8]> {
        self.query_string.as_deref()
    }

    #[cfg(test)]
    pub fn get_cookie(&self) -> Option<&[u8]> {
        self.cookie.as_deref()
    }

    #[cfg(test)]
    pub fn get_request_method(&self) -> Option<&[u8]> {
        self.request_method.as_deref()
    }

    /// The variables as PHP takes them: each name a C string and each value
    /// its bytes, a NUL included. The request fields PHP reads as C strings,
    /// `REQUEST_METHOD`, `QUERY_STRING`, `CONTENT_TYPE` and `HTTP_COOKIE`, are
    /// C strings as well.
    ///
    /// # Errors
    ///
    /// [`ExecutionError::InvalidServerVariable`] for a name, or one of those
    /// fields' values, holding a NUL byte, which PHP would read as its end.
    pub fn into_cstring_pairs(
        self,
    ) -> Result<ServerVarsCString, ExecutionError> {
        let vars = self
            .vars
            .into_iter()
            .map(|(name, value)| {
                let name = CString::new(name).map_err(|error| {
                    refused(&String::from_utf8_lossy(&error.into_vec()))
                })?;
                Ok((name, value))
            })
            .collect::<Result<_, ExecutionError>>()?;
        let content_type = request_field("CONTENT_TYPE", self.content_type)?;
        let query_string = request_field("QUERY_STRING", self.query_string)?;
        let cookie = request_field("HTTP_COOKIE", self.cookie)?;
        let request_method =
            request_field("REQUEST_METHOD", self.request_method)?;

        // PHP reads argv as C strings, which end at a NUL.
        let cli_argv_c: Vec<CString> = self
            .cli_argv
            .iter()
            .flatten()
            .map(|arg| {
                let end = arg
                    .iter()
                    .position(|&byte| byte == 0)
                    .unwrap_or(arg.len());
                CString::new(&arg[..end]).expect("cut at the first NUL")
            })
            .collect();
        let mut cli_argv_pointers: Vec<*mut std::ffi::c_char> = cli_argv_c
            .iter()
            .map(|arg| arg.as_ptr().cast_mut())
            .collect();
        cli_argv_pointers.push(std::ptr::null_mut());

        Ok(ServerVarsCString {
            vars,
            cli_argv_c,
            cli_argv_pointers,
            cli: self.cli,
            content_type,
            query_string,
            cookie,
            request_method,
        })
    }
}

/// A request field PHP reads as a C string, refused when it holds a NUL.
fn request_field(
    name: &str,
    value: Option<Vec<u8>>,
) -> Result<Option<CString>, ExecutionError> {
    value
        .map(|value| CString::new(value).map_err(|_| refused(name)))
        .transpose()
}

fn refused(name: &str) -> ExecutionError {
    ExecutionError::InvalidServerVariable {
        name: name.to_owned(),
    }
}

pub struct ServerVarsCString {
    /// Each `$_SERVER` name and its value's bytes, which PHP copies by length.
    pub vars: Vec<(CString, Vec<u8>)>,
    /// The CLI argument vector as the C strings `SG(request_info).argv`
    /// points at.
    cli_argv_c: Vec<CString>,
    cli_argv_pointers: Vec<*mut std::ffi::c_char>,
    /// Built for a CLI request, with or without a script argv.
    pub cli: bool,
    pub content_type: Option<CString>,
    pub query_string: Option<CString>,
    pub cookie: Option<CString>,
    pub request_method: Option<CString>,
}

impl ServerVarsCString {
    /// `SG(request_info).argc` and `argv`: php-cli's argv, from which PHP
    /// registers `$argv`, `$argc` and their `$_SERVER` copies. Valid while
    /// `self` lives.
    pub fn request_argv(
        &self,
    ) -> (std::ffi::c_int, *mut *mut std::ffi::c_char) {
        let argc =
            std::ffi::c_int::try_from(self.cli_argv_c.len()).unwrap_or(0);
        if argc == 0 {
            return (0, std::ptr::null_mut());
        }
        (
            argc,
            self.cli_argv_pointers
                .as_ptr()
                .cast_mut(),
        )
    }

    pub fn content_type_ptr(&self) -> *const std::ffi::c_char {
        self.content_type
            .as_ref()
            .map(|c| c.as_ptr())
            .unwrap_or(std::ptr::null())
    }

    pub fn query_string_ptr(&self) -> *mut std::ffi::c_char {
        self.query_string
            .as_ref()
            .map(|c| c.as_ptr() as *mut _)
            .unwrap_or(std::ptr::null_mut())
    }

    pub fn cookie_ptr(&self) -> *mut std::ffi::c_char {
        self.cookie
            .as_ref()
            .map(|c| c.as_ptr() as *mut _)
            .unwrap_or(std::ptr::null_mut())
    }

    pub fn request_method_ptr(&self) -> *const std::ffi::c_char {
        self.request_method
            .as_ref()
            .map(|c| c.as_ptr())
            .unwrap_or(c"GET".as_ptr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_server_vars_builder_basic() {
        let mut vars = ServerVars::new();

        vars.request_method("POST")
            .request_uri("/test")
            .query_string("foo=bar");

        assert_eq!(vars.len(), 3);
        assert_eq!(vars.get_request_method(), Some(b"POST".as_slice()));
        assert_eq!(vars.get_query_string(), Some(b"foo=bar".as_slice()));
    }

    #[test]
    fn test_server_vars_tracks_special_vars() {
        let mut vars = ServerVars::new();

        vars.set("CONTENT_TYPE", "application/json")
            .set("HTTP_COOKIE", "session=abc123")
            .set("QUERY_STRING", "id=1")
            .set("REQUEST_METHOD", "GET");

        assert_eq!(
            vars.get_content_type(),
            Some(b"application/json".as_slice())
        );
        assert_eq!(vars.get_cookie(), Some(b"session=abc123".as_slice()));
        assert_eq!(vars.get_query_string(), Some(b"id=1".as_slice()));
        assert_eq!(vars.get_request_method(), Some(b"GET".as_slice()));
    }

    #[test]
    fn test_http_header_transformation() {
        let mut vars = ServerVars::new();
        vars.http_header("Content-Type", "text/html")
            .http_header("Content-Length", "100")
            .http_header("X-Custom-Header", "value")
            .http_header("Accept-Encoding", "gzip");

        let vec = vars.into_vec();
        let map: std::collections::HashMap<_, _> = vec.into_iter().collect();

        assert_eq!(map.get("CONTENT_TYPE"), Some(&b"text/html".to_vec()));
        assert_eq!(map.get("CONTENT_LENGTH"), Some(&b"100".to_vec()));
        assert_eq!(map.get("HTTP_X_CUSTOM_HEADER"), Some(&b"value".to_vec()));
        assert_eq!(map.get("HTTP_ACCEPT_ENCODING"), Some(&b"gzip".to_vec()));
    }

    #[test]
    fn test_web_defaults() {
        let vars = ServerVars::web_defaults();
        let vec = vars.into_vec();
        let map: std::collections::HashMap<_, _> = vec.into_iter().collect();

        assert!(map.contains_key("REQUEST_TIME"));
        assert!(map.contains_key("REQUEST_TIME_FLOAT"));
        assert_eq!(map.get("GATEWAY_INTERFACE"), Some(&b"CGI/1.1".to_vec()));
    }

    #[test]
    fn test_cli_defaults() {
        let vars = ServerVars::cli_defaults();
        let vec = vars.into_vec();
        let map: std::collections::HashMap<_, _> = vec.into_iter().collect();

        // php adds REQUEST_TIME itself; the script variables come later.
        assert!(map.is_empty());
        let mut vars = ServerVars::cli_defaults();
        vars.cli_script("s.php", "s.php");
        assert_eq!(
            vars.into_vec()
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            [
                "PHP_SELF",
                "SCRIPT_NAME",
                "SCRIPT_FILENAME",
                "PATH_TRANSLATED",
                "DOCUMENT_ROOT"
            ]
        );
    }

    #[test]
    fn test_into_cstring_pairs() {
        let mut vars = ServerVars::new();

        vars.request_method("POST")
            .content_type("application/json")
            .query_string("test=1")
            .cookies("sid=xyz");

        let cstring_vars = vars
            .into_cstring_pairs()
            .expect("no NUL");

        assert!(
            cstring_vars
                .request_method
                .is_some()
        );

        assert!(
            cstring_vars
                .content_type
                .is_some()
        );

        assert!(
            cstring_vars
                .query_string
                .is_some()
        );

        assert!(cstring_vars.cookie.is_some());

        assert_eq!(cstring_vars.vars.len(), 4);
    }

    #[test]
    fn test_https_sets_scheme() {
        let mut vars_https = ServerVars::new();
        vars_https.https(true);

        let mut vars_http = ServerVars::new();
        vars_http.https(false);

        let https_vec = vars_https.into_vec();
        let http_vec = vars_http.into_vec();

        let https_map: std::collections::HashMap<_, _> = https_vec
            .into_iter()
            .collect();
        let http_map: std::collections::HashMap<_, _> =
            http_vec.into_iter().collect();

        assert_eq!(https_map.get("HTTPS"), Some(&b"on".to_vec()));
        assert_eq!(https_map.get("REQUEST_SCHEME"), Some(&b"https".to_vec()));
        assert_eq!(http_map.get("REQUEST_SCHEME"), Some(&b"http".to_vec()));
        assert!(!http_map.contains_key("HTTPS"));
    }

    #[test]
    fn test_path_info_sets_translated() {
        let mut vars = ServerVars::new();
        let doc_root = PathBuf::from("/var/www");
        vars.path_info("/extra/path", &doc_root);

        let vec = vars.into_vec();
        let map: std::collections::HashMap<_, _> = vec.into_iter().collect();

        assert_eq!(map.get("PATH_INFO"), Some(&b"/extra/path".to_vec()));
        assert_eq!(
            map.get("PATH_TRANSLATED"),
            Some(&b"/var/www/extra/path".to_vec())
        );
    }

    #[test]
    fn cli_script_keeps_bytes_that_are_not_utf8() {
        let mut vars = ServerVars::cli_defaults();
        vars.cli_script(b"run\xff.php".to_vec(), b"/srv/run\xff.php".to_vec());
        let pairs = vars
            .into_cstring_pairs()
            .expect("no NUL");
        let value = |name: &str| {
            pairs
                .vars
                .iter()
                .find(|(key, _)| key.as_bytes() == name.as_bytes())
                .map(|(_, value)| value.as_slice())
        };

        assert_eq!(value("PHP_SELF"), Some(b"run\xff.php".as_slice()));
        assert_eq!(value("SCRIPT_NAME"), Some(b"run\xff.php".as_slice()));
        assert_eq!(
            value("SCRIPT_FILENAME"),
            Some(b"/srv/run\xff.php".as_slice())
        );
        assert_eq!(
            value("PATH_TRANSLATED"),
            Some(b"/srv/run\xff.php".as_slice())
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_name_variables_keep_the_path_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let mut vars = ServerVars::new();
        vars.script_filename(Path::new(OsStr::from_bytes(b"/srv/\xff/i.php")))
            .document_root(Path::new(OsStr::from_bytes(b"/srv/\xff")))
            .path_info("/p", Path::new(OsStr::from_bytes(b"/srv/\xff")));
        let map: std::collections::HashMap<_, _> = vars
            .into_vec()
            .into_iter()
            .collect();

        assert_eq!(
            map.get("SCRIPT_FILENAME"),
            Some(&b"/srv/\xff/i.php".to_vec())
        );
        assert_eq!(map.get("DOCUMENT_ROOT"), Some(&b"/srv/\xff".to_vec()));
        assert_eq!(map.get("PATH_TRANSLATED"), Some(&b"/srv/\xff/p".to_vec()));
    }

    #[test]
    fn a_value_with_a_nul_byte_is_registered_whole() {
        let mut vars = ServerVars::new();
        vars.set("X", b"a\0b".to_vec());

        let pairs = vars
            .into_cstring_pairs()
            .expect("a NUL in a value is kept");

        assert_eq!(pairs.vars, [(c"X".to_owned(), b"a\0b".to_vec())]);
    }

    #[test]
    fn a_nul_where_php_reads_a_c_string_is_refused() {
        let refused = |name: &str, value: &[u8]| {
            let mut vars = ServerVars::new();
            vars.set(name, value);
            match vars.into_cstring_pairs() {
                Err(ExecutionError::InvalidServerVariable { name }) => name,
                other => panic!("{name}: {:?}", other.map(|pairs| pairs.vars)),
            }
        };

        for name in [
            "REQUEST_METHOD",
            "QUERY_STRING",
            "CONTENT_TYPE",
            "HTTP_COOKIE",
        ] {
            assert_eq!(refused(name, b"a\0b"), name);
        }
        assert_eq!(refused("X\0Y", b"v"), "X\0Y");
    }

    #[test]
    fn test_script_name_sets_php_self() {
        let mut vars = ServerVars::new();
        vars.script_name("/index.php");

        let vec = vars.into_vec();
        let map: std::collections::HashMap<_, _> = vec.into_iter().collect();

        assert_eq!(map.get("SCRIPT_NAME"), Some(&b"/index.php".to_vec()));
        assert_eq!(map.get("PHP_SELF"), Some(&b"/index.php".to_vec()));
    }
}
