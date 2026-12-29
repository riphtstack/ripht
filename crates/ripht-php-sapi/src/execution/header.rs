/// A single HTTP response header sent by PHP (for example via `header()`).
///
/// Header lines emitted by PHP without a valid `Name: Value` shape are skipped
/// during capture. The value is the bytes PHP sent, which need not be UTF-8.
///
/// Its [`Debug`](std::fmt::Debug) output holds the name and the value's length,
/// never the value.
#[derive(Clone, PartialEq, Eq)]
pub struct ResponseHeader {
    name: String,
    value: String,
    /// The bytes behind `value`, where they are not UTF-8.
    non_utf8_value: Option<Vec<u8>>,
}

impl ResponseHeader {
    /// Creates a response header from a name and value.
    pub fn new(name: impl Into<String>, value: impl AsRef<[u8]>) -> Self {
        let bytes = value.as_ref();
        let value = String::from_utf8_lossy(bytes);
        let non_utf8_value =
            (value.as_bytes() != bytes).then(|| bytes.to_vec());

        Self {
            name: name.into(),
            value: value.into_owned(),
            non_utf8_value,
        }
    }

    /// Returns the header name with the casing PHP sent (for example
    /// `"Content-Type"`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the header value as text, with leading whitespace after `:`
    /// trimmed. Each byte sequence that is not UTF-8 is replaced by `U+FFFD`;
    /// [`value_bytes`](Self::value_bytes) has the original.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Returns the bytes of the header value, with leading whitespace after
    /// `:` trimmed.
    pub fn value_bytes(&self) -> &[u8] {
        self.non_utf8_value
            .as_deref()
            .unwrap_or(self.value.as_bytes())
    }

    /// Parses "Name: Value" format colon-split, whitespace-trimmed.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        let colon_pos = memchr::memchr(b':', bytes)?;
        if colon_pos == 0 {
            return None;
        }

        let name_bytes = &bytes[..colon_pos];
        let mut value_start = colon_pos + 1;

        // Skip OWS after colon
        while value_start < bytes.len()
            && bytes[value_start].is_ascii_whitespace()
        {
            value_start += 1;
        }

        let value_bytes = &bytes[value_start..];

        let name_str = std::str::from_utf8(name_bytes)
            .ok()?
            .trim();
        if name_str.is_empty() {
            return None;
        }

        Some(Self::new(name_str, value_bytes))
    }
}

impl std::fmt::Debug for ResponseHeader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResponseHeader")
            .field("name", &self.name)
            .field("value_len", &self.value_bytes().len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new() {
        let h = ResponseHeader::new("Content-Type", "text/html");
        assert_eq!(h.name(), "Content-Type");
        assert_eq!(h.value(), "text/html");
    }

    #[test]
    fn debug_output_names_the_header_without_its_value() {
        let header = ResponseHeader::new("Set-Cookie", "sid=abc");

        assert_eq!(
            format!("{header:?}"),
            r#"ResponseHeader { name: "Set-Cookie", value_len: 7 }"#
        );
    }

    #[test]
    fn test_parse_basic() {
        let h =
            ResponseHeader::parse(b"Content-Type: application/json").unwrap();
        assert_eq!(h.name(), "Content-Type");
        assert_eq!(h.value(), "application/json");
    }

    #[test]
    fn test_parse_with_whitespace() {
        let h = ResponseHeader::parse(b"Content-Type:   application/json  ")
            .unwrap();
        assert_eq!(h.name(), "Content-Type");
        assert_eq!(h.value(), "application/json  ");
    }

    #[test]
    fn test_parse_empty_value() {
        let h = ResponseHeader::parse(b"X-Empty:").unwrap();
        assert_eq!(h.name(), "X-Empty");
        assert_eq!(h.value(), "");
    }

    #[test]
    fn test_parse_no_colon() {
        assert!(ResponseHeader::parse(b"InvalidHeader").is_none());
    }

    #[test]
    fn test_parse_colon_at_start() {
        assert!(ResponseHeader::parse(b": value").is_none());
    }

    #[test]
    fn test_parse_whitespace_only_name() {
        assert!(ResponseHeader::parse(b"   : value").is_none());
    }

    #[test]
    fn test_parse_colon_in_value() {
        let h = ResponseHeader::parse(b"X-Timestamp: 12:34:56").unwrap();
        assert_eq!(h.name(), "X-Timestamp");
        assert_eq!(h.value(), "12:34:56");
    }

    #[test]
    fn test_parse_non_utf8_value() {
        let h = ResponseHeader::parse(b"X-Binary: caf\xe9").unwrap();
        assert_eq!(h.name(), "X-Binary");
        assert_eq!(h.value(), "caf\u{FFFD}");
        assert_eq!(h.value_bytes(), b"caf\xe9");
    }

    #[test]
    fn test_parse_non_utf8_name() {
        assert!(ResponseHeader::parse(b"X-\xff-Header: value").is_none());
    }
}
