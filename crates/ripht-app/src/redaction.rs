//! Secret detection and redaction for environment variable names, URLs, HTTP
//! headers, and diagnostic log lines.

use std::ffi::OsStr;
use std::fmt;

/// Scrubs credentials and secrets from diagnostic text and identifies
/// sensitive environment variable names.
///
/// [`Redactor::default`] replaces redacted values with `"<redacted>"`. Use
/// [`Redactor::new`] to pick a custom placeholder. Its [`fmt::Debug`]
/// implementation always hides the replacement string.
///
/// # Examples
///
/// ```rust
/// use ripht_app::Redactor;
///
/// let redactor = Redactor::default();
///
/// // Flag sensitive environment variable names before printing them:
/// assert!(redactor.is_sensitive_key("DB_PASSWORD"));
/// assert!(redactor.is_sensitive_key("STRIPE_API_KEY"));
/// assert!(!redactor.is_sensitive_key("APP_ENV"));
///
/// // Scrub credentials from URLs, HTTP headers, and key=value text:
/// assert_eq!(
///     redactor.redact("postgres://app:hunter2@db.internal:5432/shop"),
///     "postgres://<redacted>@db.internal:5432/shop"
/// );
/// assert_eq!(
///     redactor.redact("Authorization: Bearer secret-jwt-token"),
///     "Authorization: <redacted>"
/// );
/// assert_eq!(
///     redactor.redact("user=alice&api_key=sk_live_123&mode=test"),
///     "user=alice&api_key=<redacted>&mode=test"
/// );
/// ```
#[derive(Clone, Eq, PartialEq)]
pub struct Redactor {
    replacement: String,
}

impl Redactor {
    /// Creates a redactor that substitutes `replacement` for every redacted
    /// secret.
    pub fn new(replacement: impl Into<String>) -> Self {
        Self {
            replacement: replacement.into(),
        }
    }

    /// Returns the placeholder text written in place of redacted secrets.
    pub fn replacement(&self) -> &str {
        &self.replacement
    }

    /// Reports whether an environment variable name contains a secret-bearing
    /// word.
    ///
    /// The name is split on non-alphanumeric separators (such as `_` and `-`)
    /// and matched case-insensitively against: `key`, `apikey`, `token`,
    /// `secret`, `password`, `pass`, `pwd`, `dsn`, `credential`,
    /// `credentials`, `private`, `signature`, `auth`, `authorization`, and
    /// `cookie`.
    pub fn is_sensitive_key(&self, key: impl AsRef<OsStr>) -> bool {
        key.as_ref()
            .as_encoded_bytes()
            .split(|byte| !byte.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .any(|part| {
                [
                    b"key".as_slice(),
                    b"apikey",
                    b"token",
                    b"secret",
                    b"password",
                    b"pass",
                    b"pwd",
                    b"dsn",
                    b"credential",
                    b"credentials",
                    b"private",
                    b"signature",
                    b"auth",
                    b"authorization",
                    b"cookie",
                ]
                .iter()
                .any(|word| part.eq_ignore_ascii_case(word))
            })
    }

    /// Scrubs secrets from every line of `value`, preserving `\n` and `\r\n`
    /// line endings.
    ///
    /// Redacts three patterns:
    /// 1. **URL credentials**: `scheme://user:pass@host` becomes
    ///    `scheme://<replacement>@host`.
    /// 2. **Sensitive HTTP headers**: `Authorization`, `Proxy-Authorization`,
    ///    `X-Api-Key`, `Cookie`, and `Set-Cookie`.
    /// 3. **Key-value assignments**: `key=value` and `key: value` pairs (both
    ///    quoted and unquoted, including PHP-style bracketed or percent-encoded
    ///    keys such as `token[0]=...`) for common secret key names.
    pub fn redact(&self, value: &str) -> String {
        let mut output = String::with_capacity(value.len());

        for line in value.split_inclusive('\n') {
            let (content, ending) = if let Some(content) = line.strip_suffix("\r\n") {
                (content, "\r\n")
            } else if let Some(content) = line.strip_suffix('\n') {
                (content, "\n")
            } else {
                (line, "")
            };

            output.push_str(&self.redact_line(content));
            output.push_str(ending);
        }

        output
    }

    fn redact_line(&self, line: &str) -> String {
        let line = self.redact_url_credentials(line);
        let line = self.redact_headers(&line);

        self.redact_assignments(&line)
    }

    fn redact_headers(&self, line: &str) -> String {
        const NAMES: &[&str] = &[
            "proxy-authorization",
            "authorization",
            "x-api-key",
            "set-cookie",
            "cookie",
        ];
        let lower = line.to_ascii_lowercase();
        let mut headers = Vec::new();

        for name in NAMES {
            let prefix = format!("{name}:");
            let mut search_from = 0;

            while let Some(offset) = lower[search_from..].find(&prefix) {
                let index = search_from + offset;

                if is_secret_boundary_before(line.as_bytes(), index) {
                    headers.push((index, *name));
                }

                search_from = index + name.len();
            }
        }

        headers.sort_unstable_by_key(|(index, _)| *index);
        headers.dedup_by_key(|(index, _)| *index);
        if headers.is_empty() {
            return line.to_owned();
        }

        let mut output = String::with_capacity(line.len());
        let mut copied_through = 0;

        for (position, (index, name)) in headers.iter().enumerate() {
            let mut value_start = index + name.len() + 1;

            while line
                .as_bytes()
                .get(value_start)
                .is_some_and(u8::is_ascii_whitespace)
            {
                value_start += 1;
            }

            let value_end = headers
                .get(position + 1)
                .map(|(next, _)| *next)
                .unwrap_or(line.len());

            output.push_str(&line[copied_through..value_start]);
            output.push_str(&self.replacement);
            copied_through = value_end;
        }

        output.push_str(&line[copied_through..]);

        output
    }

    fn redact_assignments(&self, line: &str) -> String {
        let bytes = line.as_bytes();
        let mut output = String::with_capacity(line.len());
        let mut copied_through = 0;
        let mut index = 0;

        while index < bytes.len() {
            if !is_secret_boundary_before(bytes, index) {
                index = next_char_boundary(line, index);

                continue;
            }

            let key_end = assignment_key_end(line, index);

            if key_end == index {
                index = next_char_boundary(line, index);

                continue;
            }

            if !is_secret_assignment(&line[index..key_end]) {
                index = key_end;

                continue;
            }

            let mut separator = key_end;

            while separator < bytes.len() && bytes[separator].is_ascii_whitespace() {
                separator += 1;
            }

            if !matches!(bytes.get(separator), Some(b'=' | b':')) {
                index = key_end;

                continue;
            }

            let mut value_start = separator + 1;

            while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace() {
                value_start += 1;
            }

            if value_start == bytes.len() {
                index = value_start;

                continue;
            }

            let value_end = secret_value_end(line, value_start);

            output.push_str(&line[copied_through..value_start]);
            output.push_str(&self.replacement);
            copied_through = value_end;
            index = value_end;
        }

        output.push_str(&line[copied_through..]);

        output
    }

    fn redact_url_credentials(&self, line: &str) -> String {
        let mut output = String::with_capacity(line.len());
        let mut copied_through = 0;
        let mut index = 0;

        while let Some(scheme_offset) = line[index..].find("://") {
            let scheme = index + scheme_offset;
            let authority_start = scheme + 3;
            let authority_end = line[authority_start..]
                .find(|character: char| {
                    character.is_ascii_whitespace() || matches!(character, '/' | '?' | '#')
                })
                .map(|offset| authority_start + offset)
                .unwrap_or(line.len());
            let authority = &line[authority_start..authority_end];
            let Some(at) = authority.rfind('@') else {
                index = authority_end;

                continue;
            };

            output.push_str(&line[copied_through..authority_start]);
            output.push_str(&self.replacement);
            output.push('@');
            copied_through = authority_start + at + 1;
            index = authority_end;
        }

        output.push_str(&line[copied_through..]);

        output
    }
}

impl fmt::Debug for Redactor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Redactor { replacement: <redacted> }")
    }
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new("<redacted>")
    }
}

fn assignment_key_end(line: &str, start: usize) -> usize {
    let key = &line[start..];
    let mut depth = 0_usize;

    key.char_indices()
        .find(|(offset, character)| {
            let encoded = key[*offset..].get(..3);

            if *character == '[' || encoded.is_some_and(|value| value.eq_ignore_ascii_case("%5b")) {
                depth += 1;

                return false;
            }

            if *character == ']' || encoded.is_some_and(|value| value.eq_ignore_ascii_case("%5d")) {
                depth = depth.saturating_sub(1);

                return false;
            }

            if depth > 0 && !matches!(character, '=' | '&' | ';') {
                return false;
            }

            !character.is_ascii_alphanumeric() && !matches!(character, '%' | '_' | '-')
        })
        .map_or(line.len(), |(offset, _)| start + offset)
}

fn is_secret_assignment(key: &str) -> bool {
    const KEYS: &[&str] = &[
        "auth",
        "token",
        "access_token",
        "refresh_token",
        "api_key",
        "apikey",
        "secret",
        "client_secret",
        "password",
        "pass",
        "pwd",
        "db_password",
        "private_key",
        "signature",
        "credential",
        "credentials",
        "dsn",
        "authorization",
        "cookie",
        "x-api-key",
        "proxy-authorization",
    ];
    let Ok(key) = percent_encoding::percent_decode_str(key).decode_utf8() else {
        return false;
    };
    let (name, mut indices) = key.split_at(key.find('[').unwrap_or(key.len()));

    if !KEYS
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
    {
        return false;
    }

    while let Some(index) = indices.strip_prefix('[') {
        let Some((_, rest)) = index.split_once(']') else {
            return false;
        };

        indices = rest;
    }

    indices.is_empty()
}

fn is_secret_boundary_before(bytes: &[u8], index: usize) -> bool {
    index == 0
        || !matches!(
            bytes[index - 1],
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-'
        )
}

fn next_char_boundary(value: &str, index: usize) -> usize {
    index
        + value[index..]
            .chars()
            .next()
            .expect("index is in bounds")
            .len_utf8()
}

fn secret_value_end(value: &str, start: usize) -> usize {
    let bytes = value.as_bytes();
    let quote = matches!(bytes[start], b'\'' | b'\"').then_some(bytes[start]);
    let mut index = if quote.is_some() { start + 1 } else { start };

    while index < bytes.len() {
        if quote.is_some_and(|quote| bytes[index] == quote) {
            return index + 1;
        }
        if quote.is_none()
            && matches!(
                bytes[index],
                b'&' | b';' | b',' | b' ' | b'\t' | b'\r' | b'\n'
            )
        {
            return index;
        }

        index = next_char_boundary(value, index);
    }

    value.len()
}
