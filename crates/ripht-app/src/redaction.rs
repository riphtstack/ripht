//! Secret detection and redaction for environment variable names, URLs, HTTP
//! headers, and diagnostic log lines.

use std::borrow::Cow;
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
    /// `passwd`, `passwords`, `passphrase`, `pwd`, `pw`, `dsn`, `credential`,
    /// `credentials`, `private`, `signature`, `auth`, `authorization`, `cookie`,
    /// or `cookies`.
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
    ///    This covers JSON members, HTTP headers, query strings, and PHP
    ///    comparisons, with bracketed or percent-encoded names such as
    ///    `user[password]=...`.
    ///
    /// A quoted value is hidden up to its closing quote, or to the end of the
    /// line when the quote closes on a later one. An `Authorization`, `Cookie`,
    /// or `X-Api-Key` header, PHP's `PHP_AUTH_USER`, `PHP_AUTH_PW` and
    /// `PHP_AUTH_DIGEST`, a value that starts with `Bearer` or `Basic`, an
    /// object, and an array are hidden to the end of the line. Any other value
    /// ends at whitespace, `&`, `;`, or `,`. When it assigns a second sensitive
    /// name, as in `DB_PASSWORD= token=...`, that name and its value are hidden
    /// too.
    ///
    /// These secrets are **not** hidden:
    /// - a value on a later line than its name, as in `var_dump` output,
    ///   pretty-printed JSON objects and arrays, and keys that span lines
    /// - PHP `serialize` output
    /// - a name and a value listed side by side, as in
    ///   `["Authorization", "Bearer ..."]` or `--password ...`
    /// - a name that goes on after the sensitive word with a dot, a space or
    ///   other punctuation, as in `credentials.code=...`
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

            let content = self.redact_url_credentials(content);

            output.push_str(&self.redact_assignments(&content));
            output.push_str(ending);
        }

        output
    }

    fn redact_url_credentials(&self, line: &str) -> String {
        let mut output = String::with_capacity(line.len());
        let mut rest = line;

        while let Some(colon) = rest.find(':') {
            let (scheme, after_colon) = rest.split_at(colon + 1);
            let Some(authority) = after_slashes(after_colon) else {
                output.push_str(scheme);
                rest = after_colon;

                continue;
            };

            output.push_str(&rest[..rest.len() - authority.len()]);
            rest = authority;

            if let Some(at) = authority[..authority_length(authority)].rfind('@') {
                output.push_str(&self.replacement);
                rest = &authority[at..];
            }
        }

        output.push_str(rest);

        output
    }

    fn redact_assignments(&self, line: &str) -> String {
        let mut output = String::with_capacity(line.len());
        let mut rest = line;

        while let Some(start) = rest.find(is_name_character) {
            let name = Name::read(rest, start);
            let Some(value) = self.sensitive_value(&name) else {
                output.push_str(&rest[..rest.len() - name.after.len()]);
                rest = name.after;

                continue;
            };
            let quote = opening_quote(value);
            let secret = &value[quote.len()..];

            output.push_str(&rest[..rest.len() - secret.len()]);
            output.push_str(&self.replacement);
            rest = if quote.is_empty() {
                self.after_unquoted(name, value)
            } else {
                from_closing_quote(secret, quote)
            };
        }

        output.push_str(rest);

        output
    }

    /// The value `name` is assigned, when the name is sensitive.
    fn sensitive_value<'line>(&self, name: &Name<'line>) -> Option<&'line str> {
        let value = assigned_value(name.after)?;
        let sensitive =
            self.is_sensitive_key(&*name.text) || self.is_sensitive_key(name.without_escape());

        sensitive.then_some(value)
    }

    /// The text after the unquoted `value` of the sensitive `name`.
    fn after_unquoted<'line>(&self, mut name: Name<'line>, mut value: &'line str) -> &'line str {
        while !name.is_credential_header() && !has_several_words(value) {
            // In `DB_PASSWORD= Authorization: Bearer x`, the secret ends where
            // the value of the second name ends.
            let Some((inner_name, inner_value)) = self
                .assignment_in(value)
                .or_else(|| self.assignment_on_next_line(value))
            else {
                let after = from_word_end(value);

                // `print_r` writes an object as `App\User Object ( ... )`.
                return if after.trim_start().starts_with("Object ") {
                    ""
                } else {
                    after
                };
            };
            let quote = opening_quote(inner_value);

            if !quote.is_empty() {
                let closing = from_closing_quote(&inner_value[quote.len()..], quote);

                return closing.strip_prefix(quote).unwrap_or(closing);
            }

            (name, value) = (inner_name, inner_value);
        }

        ""
    }

    /// The sensitive name `value` starts with, as in `$token = 'x'`, and the
    /// value of that name.
    fn assignment_in<'line>(&self, value: &'line str) -> Option<(Name<'line>, &'line str)> {
        let name = Name::read(value.trim_start_matches('$'), 0);
        let value = self.sensitive_value(&name)?;

        Some((name, value))
    }

    /// The sensitive name after the last escaped line break in the first word
    /// of `value`, as in `x\r\nCookie: sid=y`, and the value of that name.
    fn assignment_on_next_line<'line>(
        &self,
        value: &'line str,
    ) -> Option<(Name<'line>, &'line str)> {
        let word = &value[..value.len() - from_word_end(value).len()];
        let name = Name::read(value, word.rfind("\\n")? + 1);
        let value = self.sensitive_value(&name)?;

        Some((name, value))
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
            b"pw",
            b"dsn",
            b"credential",
            b"credentials",
            b"private",
            b"signature",
            b"auth",
            b"authorization",
            b"cookie",
            b"cookies",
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

/// The text after `//`, which PHP's `json_encode` writes as `\/\/`.
fn after_slashes(text: &str) -> Option<&str> {
    text.trim_start_matches('\\')
        .strip_prefix('/')?
        .trim_start_matches('\\')
        .strip_prefix('/')
}

/// How long the `user:password@host:port` part of a URL is.
fn authority_length(authority: &str) -> usize {
    authority
        .find(|character: char| {
            character.is_ascii_whitespace() || matches!(character, '/' | '?' | '#' | '"')
        })
        .unwrap_or(authority.len())
}

/// A name in a line, and the text after it.
struct Name<'line> {
    /// Percent-decoded, with the brackets of `user[password]`.
    text: Cow<'line, str>,
    after_backslash: bool,
    after: &'line str,
}

impl<'line> Name<'line> {
    fn read(line: &'line str, start: usize) -> Self {
        let (before, name) = line.split_at(start);
        let (name, after) = name.split_at(name_length(name));

        Self {
            text: percent_encoding::percent_decode_str(name).decode_utf8_lossy(),
            after_backslash: before.ends_with('\\'),
            after: after_visibility(after).unwrap_or(after),
        }
    }

    /// `token` for the `ntoken` in `a=b\ntoken=x`, where the backslash and the
    /// first letters are an escape such as `\n` or `\u0026`.
    fn without_escape(&self) -> &str {
        let escape = match self.text.as_bytes() {
            [b'n' | b'r' | b't', ..] => 1,
            [b'u', a, b, c, d, ..] if [a, b, c, d].iter().all(|byte| byte.is_ascii_hexdigit()) => 5,
            _ => 0,
        };

        &self.text[if self.after_backslash { escape } else { 0 }..]
    }

    /// Whether the name holds an `Authorization`, `Cookie`, or `X-Api-Key`
    /// header, as `Set-Cookie` and `$_SERVER['HTTP_AUTHORIZATION']` do, or a
    /// part of one, as `PHP_AUTH_PW` does.
    fn is_credential_header(&self) -> bool {
        let name = self.text.to_ascii_lowercase();

        [
            "authorization",
            "cookie",
            "x-api-key",
            "x_api_key",
            "php_auth_",
        ]
        .iter()
        .any(|header| name.contains(header))
    }
}

fn is_name_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '%' | '_' | '-')
}

/// How long the name at the start of `text` is, with any brackets after it.
fn name_length(text: &str) -> usize {
    let mut depth = 0_usize;

    for (index, character) in text.char_indices() {
        let is_bracket = |bracket: char, encoded: &str| {
            character == bracket
                || text[index..]
                    .get(..3)
                    .is_some_and(|start| start.eq_ignore_ascii_case(encoded))
        };

        if index > 0 && is_bracket('[', "%5b") {
            depth += 1;
        } else if depth > 0 && is_bracket(']', "%5d") {
            depth -= 1;
        } else if depth > 0 && matches!(character, '=' | '&' | ';' | ':')
            || depth == 0 && !is_name_character(character)
        {
            return index;
        }
    }

    text.len()
}

/// The text after what `print_r` writes behind the name of a property that
/// is not public: `[password:protected]` or `[password:App\User:private]`.
fn after_visibility(after_name: &str) -> Option<&str> {
    let visibility = after_name.strip_prefix(':')?;
    let after = visibility.strip_prefix("protected]").or_else(|| {
        let (class, private) = visibility.split_once(':')?;

        private
            .strip_prefix("private]")
            .filter(|_| !class.contains(char::is_whitespace))
    })?;

    after.starts_with(" =>").then_some(after)
}

/// The value a name is assigned or compared to, read from the text after the
/// name.
fn assigned_value(after_name: &str) -> Option<&str> {
    let operator = after_name
        .trim_start_matches(['\\', '"', '\'', '`', ']'])
        .trim_start();

    // `Auth::user()` is a PHP static call.
    if operator.starts_with("::") {
        return None;
    }

    let value = operator
        .trim_start_matches(['!', '?', '.'])
        .strip_prefix(['=', ':'])?
        .trim_start_matches(['=', '>'])
        .trim_start();

    (!value.is_empty()).then_some(value)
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

/// The rest of `text`, which follows an opening `quote`, from the closing one.
fn from_closing_quote<'line>(text: &'line str, quote: &str) -> &'line str {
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
                return &text[index - backslashes.min(escapes)..];
            }
        }

        backslashes = 0;
    }

    ""
}

/// Whether the words after the first one of an unquoted `value` belong to it,
/// as in an array, an object, or `Bearer x`.
fn has_several_words(value: &str) -> bool {
    ["{", "[", "(", "array", "basic ", "bearer "]
        .iter()
        .any(|start| {
            value
                .get(..start.len())
                .is_some_and(|text| text.eq_ignore_ascii_case(start))
        })
}

fn from_word_end(value: &str) -> &str {
    let end = value.find(|character: char| {
        character.is_ascii_whitespace() || matches!(character, '&' | ';' | ',')
    });

    &value[end.unwrap_or(value.len())..]
}
