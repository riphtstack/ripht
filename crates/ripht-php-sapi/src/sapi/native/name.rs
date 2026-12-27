//! Validation helpers checking whether a byte string is a valid PHP identifier
//! or fully-qualified function/class name.

/// Words PHP's scanner reads as keywords in any case
/// (`Zend/zend_language_scanner.l`). A script cannot declare a function or
/// class whose short name is one of them, and reaches a native of that name
/// only fully qualified. `readonly` and `enum` are absent: PHP reads both as
/// function names.
const KEYWORDS: [&str; 78] = [
    "__class__",
    "__dir__",
    "__file__",
    "__function__",
    "__halt_compiler",
    "__line__",
    "__method__",
    "__namespace__",
    "__property__",
    "__trait__",
    "abstract",
    "and",
    "array",
    "as",
    "break",
    "callable",
    "case",
    "catch",
    "class",
    "clone",
    "const",
    "continue",
    "declare",
    "default",
    "die",
    "do",
    "echo",
    "else",
    "elseif",
    "empty",
    "enddeclare",
    "endfor",
    "endforeach",
    "endif",
    "endswitch",
    "endwhile",
    "eval",
    "exit",
    "extends",
    "final",
    "finally",
    "fn",
    "for",
    "foreach",
    "function",
    "global",
    "goto",
    "if",
    "implements",
    "include",
    "include_once",
    "instanceof",
    "insteadof",
    "interface",
    "isset",
    "list",
    "match",
    "namespace",
    "new",
    "or",
    "print",
    "private",
    "protected",
    "public",
    "require",
    "require_once",
    "return",
    "static",
    "switch",
    "throw",
    "trait",
    "try",
    "unset",
    "use",
    "var",
    "while",
    "xor",
    "yield",
];

/// Returns `true` if `name` is a single valid PHP identifier
/// (`[A-Za-z_\x80-\xff][A-Za-z0-9_\x80-\xff]*`), such as a parameter name or
/// one namespace segment.
///
/// ```
/// use ripht_php_sapi::native::is_php_identifier;
///
/// assert!(is_php_identifier(b"slugify"));
/// assert!(!is_php_identifier(b"2fast"));
/// ```
pub fn is_php_identifier(name: &[u8]) -> bool {
    let start = |byte: &u8| {
        byte.is_ascii_alphabetic() || *byte == b'_' || *byte >= 0x80
    };

    name.split_first()
        .is_some_and(|(first, rest)| {
            start(first)
                && rest
                    .iter()
                    .all(|byte| start(byte) || byte.is_ascii_digit())
        })
}

/// Validates a fully-qualified PHP function or class name (without a leading
/// `\`), returning an explanation if invalid or `None` if valid.
///
/// Every `\`-separated segment must pass [`is_php_identifier`], the leading
/// segment cannot be `namespace`, and the final short name cannot be a PHP
/// keyword (keywords are allowed in namespace segments).
///
/// ```
/// use ripht_php_sapi::native::php_name_problem;
///
/// assert_eq!(php_name_problem(b"App\\Text\\slugify"), None);
/// assert!(php_name_problem(b"App\\echo").is_some());
/// ```
pub fn php_name_problem(name: &[u8]) -> Option<&'static str> {
    if name.is_empty() {
        return Some("the name is empty");
    }

    for segment in name.split(|byte| *byte == b'\\') {
        if segment.is_empty() {
            return Some(
                "a namespace segment is empty (a leading, trailing, or doubled \\)",
            );
        }
        if !is_php_identifier(segment) {
            return Some("a namespace segment is not a PHP identifier");
        }
    }

    let relative = br"namespace\";
    if name
        .get(..relative.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(relative))
    {
        return Some("a name starting with namespace\\ is relative in PHP");
    }

    let short = name
        .rsplit(|byte| *byte == b'\\')
        .next()
        .unwrap_or(name);
    KEYWORDS
        .iter()
        .any(|keyword| {
            keyword
                .as_bytes()
                .eq_ignore_ascii_case(short)
        })
        .then_some("the short name is a PHP keyword")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_php_code_can_call_pass() {
        for name in [
            "slugify",
            "Acme\\Text\\slugify",
            "_Ünïcode\\ñame2",
            "Acme\\List\\slugify",
            "Acme\\readonly",
            "Acme\\enum",
        ] {
            assert_eq!(php_name_problem(name.as_bytes()), None, "{name}");
        }
    }

    #[test]
    fn a_name_php_reads_as_relative_is_refused() {
        for name in ["namespace\\f", "NameSpace\\Acme\\f"] {
            assert_eq!(
                php_name_problem(name.as_bytes()),
                Some("a name starting with namespace\\ is relative in PHP"),
                "{name}"
            );
        }
    }

    #[test]
    fn a_keyword_short_name_is_refused() {
        for name in ["list", "Acme\\ECHO", "Acme\\namespace", "__halt_compiler"]
        {
            assert_eq!(
                php_name_problem(name.as_bytes()),
                Some("the short name is a PHP keyword"),
                "{name}"
            );
        }
    }

    #[test]
    fn identifiers_take_bytes_above_ascii() {
        assert!(is_php_identifier("ñame_2".as_bytes()));
        assert!(!is_php_identifier(b"2name"));
        assert!(!is_php_identifier(b"a\\b"));
        assert!(!is_php_identifier(b""));
    }
}
