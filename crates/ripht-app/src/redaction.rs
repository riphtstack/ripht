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
    /// The name is split into parts at non-alphanumeric separators (such as `_`
    /// and `-`). Each part is read whole and as its camelCase words, so
    /// `accessToken` is also `access` and `Token`, and `JWTSecret` is also
    /// `JWT` and `Secret`.
    ///
    /// The name is sensitive when one of these, in any letter case and without
    /// the digits at its end, ends in `password` (as in `PGPASSWORD`) or is
    /// `key`, `apikey`, `token`, `tokens`, `secret`, `secrets`, `pass`,
    /// `passwd`, `passwords`, `passphrase`, `pwd`, `dsn`, `credential`,
    /// `credentials`, `private`, `signature`, `auth`, `authorization`, or
    /// `cookie`.
    pub fn is_sensitive_key(&self, key: impl AsRef<OsStr>) -> bool {
        key.as_ref()
            .as_encoded_bytes()
            .split(|byte| !byte.is_ascii_alphanumeric())
            .any(|part| is_sensitive_word(part) || camel_case_words(part).any(is_sensitive_word))
    }

    /// Scrubs secrets from every line of `value`, preserving `\n` and `\r\n`
    /// line endings.
    ///
    /// Hides two things, one line at a time:
    /// 1. **URL credentials**: `scheme://user:pass@host` becomes
    ///    `scheme://<replacement>@host`.
    /// 2. **Values of sensitive names**: the value in `name=value`,
    ///    `name: value`, and `name => value` when
    ///    [`is_sensitive_key`](Self::is_sensitive_key) is `true` for the name.
    ///    This covers JSON members, HTTP headers, and query strings, with
    ///    bracketed or percent-encoded names such as `user[password]=...`.
    ///
    /// A quoted value is hidden up to its closing quote. The value of an
    /// `Authorization`, `Cookie`, or `X-Api-Key` header, an object, and an
    /// array are hidden to the end of the line. Any other value ends at
    /// whitespace, `&`, `;`, or `,`.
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

        self.redact_assignments(&line)
    }

    fn redact_assignments(&self, line: &str) -> String {
        let mut output = String::with_capacity(line.len());
        let mut copied_through = 0;
        let mut index = 0;

        while let Some(offset) = line[index..].find(is_name_character) {
            let start = index + offset;
            index = name_end(line, start);

            let name =
                percent_encoding::percent_decode_str(&line[start..index]).decode_utf8_lossy();

            if !self.is_sensitive_key(&*name) {
                continue;
            }

            let Some(value) = assigned_value(&line[index..]) else {
                continue;
            };
            let quote = opening_quote(value);
            let secret = &value[quote.len()..];
            let secret_length = if !quote.is_empty() {
                quoted_length(secret, quote)
            } else if secret.starts_with(['{', '[']) || is_credential_header(&name) {
                secret.len()
            } else {
                secret
                    .find(|character: char| {
                        character.is_ascii_whitespace() || matches!(character, '&' | ';' | ',')
                    })
                    .unwrap_or(secret.len())
            };
            let secret_start = line.len() - secret.len();

            output.push_str(&line[copied_through..secret_start]);
            output.push_str(&self.replacement);
            copied_through = secret_start + secret_length;
            index = copied_through;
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

fn is_sensitive_word(word: &[u8]) -> bool {
    let digits = word
        .iter()
        .rev()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let word = &word[..word.len() - digits];

    word.last_chunk::<8>()
        .is_some_and(|ending| ending.eq_ignore_ascii_case(b"password"))
        || [
            b"key".as_slice(),
            b"apikey",
            b"token",
            b"tokens",
            b"secret",
            b"secrets",
            b"pass",
            b"passwd",
            b"passwords",
            b"passphrase",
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
        .any(|sensitive| word.eq_ignore_ascii_case(sensitive))
}

/// Splits `accessToken` before `Token` and `JWTSecret` before `Secret`.
fn camel_case_words(part: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut start = 0;

    (1..=part.len())
        .filter(|&end| {
            end == part.len()
                || part[end].is_ascii_uppercase()
                    && (!part[end - 1].is_ascii_uppercase()
                        || part.get(end + 1).is_some_and(u8::is_ascii_lowercase))
        })
        .map(move |end| {
            let word = &part[start..end];
            start = end;

            word
        })
}

fn is_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '%' | '_' | '-')
}

/// Where the name starting at `start` ends, with any text in brackets after it.
fn name_end(line: &str, start: usize) -> usize {
    let name = &line[start..];
    let mut depth = 0_usize;

    name.char_indices()
        .find(|(offset, character)| {
            let encoded = name[*offset..].get(..3);

            if *offset > 0
                && (*character == '['
                    || encoded.is_some_and(|value| value.eq_ignore_ascii_case("%5b")))
            {
                depth += 1;

                return false;
            }

            if depth > 0
                && (*character == ']'
                    || encoded.is_some_and(|value| value.eq_ignore_ascii_case("%5d")))
            {
                depth -= 1;

                return false;
            }

            if depth > 0 {
                return matches!(character, '=' | '&' | ';' | ':');
            }

            !is_name_character(*character)
        })
        .map_or(line.len(), |(offset, _)| start + offset)
}

/// The value a name is assigned, read from the text after the name.
fn assigned_value(after_name: &str) -> Option<&str> {
    let separator = after_name
        .trim_start_matches(['\\', '"', '\'', ']'])
        .trim_start();
    let value = separator
        .strip_prefix("=>")
        .or_else(|| separator.strip_prefix('='))
        .or_else(|| separator.strip_prefix(':'))?
        .trim_start();

    // `Auth::user()` is a PHP static call.
    (!value.is_empty() && !separator.starts_with("::")).then_some(value)
}

/// The quote `value` opens with, or an empty string. JSON inside a JSON string
/// opens with `\"`, so the quote includes the backslashes before it.
fn opening_quote(value: &str) -> &str {
    let unescaped = value.trim_start_matches('\\');

    if unescaped.starts_with(['"', '\'']) {
        &value[..=value.len() - unescaped.len()]
    } else {
        ""
    }
}

/// How much of `text`, which follows an opening `quote`, comes before the
/// closing one.
fn quoted_length(text: &str, quote: &str) -> usize {
    let escapes = quote.len() - 1;
    let mut backslashes = 0;

    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\\' {
            backslashes += 1;

            continue;
        }

        if byte == quote.as_bytes()[escapes] {
            // Each level of nesting doubles the backslashes of the text inside it.
            let escaped = backslashes > escapes && (backslashes - escapes) / (escapes + 1) % 2 == 1;
            // SQL and CSV double a quote inside a value: `'it''s'`.
            let continues = text[index + 1..]
                .starts_with(|next: char| next.is_alphanumeric() || next == char::from(byte));

            if !escaped && !continues {
                return index - backslashes.min(escapes);
            }
        }

        backslashes = 0;
    }

    text.len()
}

/// Whether `name` is an `Authorization`, `Cookie`, or `X-Api-Key` header,
/// including `Proxy-Authorization`, `Set-Cookie`, and PHP's `HTTP_COOKIE`.
fn is_credential_header(name: &str) -> bool {
    let name = name.trim_end_matches(']').to_ascii_lowercase();

    ["authorization", "cookie", "x-api-key"]
        .iter()
        .any(|header| name.ends_with(header))
}
