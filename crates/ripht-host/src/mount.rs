//! Extra routes served beside the PHP application.
//!
//! A [`RouteMount`] pairs a validated [`MountPrefix`] with an axum router.
//! [`ServerBuilder::mount`](crate::ServerBuilder::mount) validates every mount
//! before the listener binds or any worker starts, so a bad mount is a typed
//! error rather than a panic inside a running host.

use std::any::Any;
use std::error::Error;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use axum::Router;

/// A validated URL path prefix that a [`RouteMount`] is served under.
///
/// A prefix starts with `/`, names at least one segment, has no empty segment
/// and no trailing `/`, has no `.` or `..` segment, and every other byte is an
/// RFC 3986 unreserved ASCII character (`A-Z a-z 0-9 - . _ ~`) or a `/` between
/// segments.
///
/// Conforming clients and proxies remove dot segments before they send a
/// request, so a router mounted at `/a/./b` or `/..` names a path such a
/// request cannot carry. A dot inside a longer segment (`/v1.2`, `/.well-known`, `/a..b`) is
/// an ordinary character and stays valid.
///
/// That is deliberately narrower than what axum tolerates. `{`, `}`, `*`, and
/// `:` are router syntax, `?` and `#` cannot appear in a request path, and `%`
/// and non-ASCII characters reach the router percent-encoded. Whitespace and
/// control characters are refused with them, so a prefix is safe to embed in a
/// route, a log line, and a redirect without further escaping.
///
/// ```
/// use ripht_host::MountPrefix;
///
/// let prefix = MountPrefix::new("/api/v1")?;
///
/// assert!(prefix.overlaps("/api"));
/// assert!(!prefix.overlaps("/api-v2"));
/// assert!(MountPrefix::new("/api/{id}").is_err());
/// # Ok::<(), ripht_host::MountPrefixError>(())
/// ```
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct MountPrefix(String);

impl MountPrefix {
    /// Validates `prefix` against the grammar above.
    ///
    /// # Errors
    ///
    /// Returns [`MountPrefixError`] naming the first rule the text breaks.
    pub fn new(prefix: &str) -> Result<Self, MountPrefixError> {
        if !prefix.starts_with('/') {
            return Err(MountPrefixError::MissingLeadingSlash {
                prefix: prefix.to_string(),
            });
        }

        if prefix.len() == 1 {
            return Err(MountPrefixError::NoSegment {
                prefix: prefix.to_string(),
            });
        }

        if let Some(character) = prefix
            .chars()
            .find(|character| !is_prefix_character(*character))
        {
            return Err(MountPrefixError::InvalidCharacter {
                prefix: prefix.to_string(),
                character,
            });
        }

        if prefix.ends_with('/') {
            return Err(MountPrefixError::TrailingSlash {
                prefix: prefix.to_string(),
            });
        }

        if prefix.contains("//") {
            return Err(MountPrefixError::EmptySegment {
                prefix: prefix.to_string(),
            });
        }

        if prefix
            .split('/')
            .any(|segment| matches!(segment, "." | ".."))
        {
            return Err(MountPrefixError::DotSegment {
                prefix: prefix.to_string(),
            });
        }

        Ok(Self(prefix.to_string()))
    }

    /// Returns the validated prefix text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Reports whether this prefix and `other` claim any of the same paths.
    ///
    /// They overlap when they are equal or one contains the other as whole
    /// leading segments: `/api` overlaps `/api` and `/api/v1`, and does not
    /// overlap `/api-v2`. `other` is usually another prefix or a host route
    /// such as the status path.
    ///
    /// `other` is not validated. It must be a non-empty absolute path, meaning
    /// it starts with `/`; any other text answers `false`, the empty string
    /// included. The root `/` is an absolute path that overlaps only an equal
    /// prefix, and no prefix equals it, so it answers `false` too.
    #[must_use]
    pub fn overlaps(&self, other: &str) -> bool {
        if other.is_empty() {
            return false;
        }

        let this = self.as_str();

        this == other || contains_segments(this, other) || contains_segments(other, this)
    }
}

impl fmt::Display for MountPrefix {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn is_prefix_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '.' | '_' | '~' | '/')
}

/// Reports whether `inner` extends `outer` by whole leading segments.
fn contains_segments(outer: &str, inner: &str) -> bool {
    inner
        .strip_prefix(outer)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Text that is not a valid [`MountPrefix`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MountPrefixError {
    /// The text does not start with `/`.
    #[non_exhaustive]
    MissingLeadingSlash {
        /// The rejected text.
        prefix: String,
    },
    /// The text is exactly `/`, which names no segment.
    #[non_exhaustive]
    NoSegment {
        /// The rejected text.
        prefix: String,
    },
    /// The text ends with `/`.
    #[non_exhaustive]
    TrailingSlash {
        /// The rejected text.
        prefix: String,
    },
    /// The text contains `//`.
    #[non_exhaustive]
    EmptySegment {
        /// The rejected text.
        prefix: String,
    },
    /// A segment of the text is `.` or `..`.
    #[non_exhaustive]
    DotSegment {
        /// The rejected text.
        prefix: String,
    },
    /// The text contains a character outside the allowed set.
    #[non_exhaustive]
    InvalidCharacter {
        /// The rejected text.
        prefix: String,
        /// The first character outside the allowed set.
        character: char,
    },
}

impl MountPrefixError {
    /// Returns the rejected text.
    #[must_use]
    pub fn prefix(&self) -> &str {
        match self {
            Self::MissingLeadingSlash { prefix }
            | Self::NoSegment { prefix }
            | Self::TrailingSlash { prefix }
            | Self::EmptySegment { prefix }
            | Self::DotSegment { prefix }
            | Self::InvalidCharacter { prefix, .. } => prefix,
        }
    }

    /// Returns the rule the text broke.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::MissingLeadingSlash { .. } => "a mount prefix must start with '/'",
            Self::NoSegment { .. } => "a mount prefix must name at least one segment",
            Self::TrailingSlash { .. } => "a mount prefix must not end with '/'",
            Self::EmptySegment { .. } => "a mount prefix must not contain an empty segment",
            Self::DotSegment { .. } => "a mount prefix must not contain a '.' or '..' segment",
            Self::InvalidCharacter { .. } => {
                "a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/'"
            }
        }
    }

    /// Returns a stable reason code for the failure category.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MissingLeadingSlash { .. } => "mount_prefix.missing_leading_slash",
            Self::NoSegment { .. } => "mount_prefix.no_segment",
            Self::TrailingSlash { .. } => "mount_prefix.trailing_slash",
            Self::EmptySegment { .. } => "mount_prefix.empty_segment",
            Self::DotSegment { .. } => "mount_prefix.dot_segment",
            Self::InvalidCharacter { .. } => "mount_prefix.invalid_character",
        }
    }
}

impl fmt::Display for MountPrefixError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "mount prefix {:?} is invalid: {}",
            self.prefix(),
            self.reason()
        )?;

        match self {
            Self::InvalidCharacter { character, .. } => write!(formatter, " (found {character:?})"),
            _ => Ok(()),
        }
    }
}

impl Error for MountPrefixError {}

/// An axum router served under a validated [`MountPrefix`].
///
/// Pass it to [`ServerBuilder::mount`](crate::ServerBuilder::mount). The router
/// sees paths with the prefix stripped, exactly as with [`Router::nest`].
#[derive(Clone, Debug)]
pub struct RouteMount {
    prefix: MountPrefix,
    router: Router,
}

impl RouteMount {
    /// Pairs `router` with the prefix it is served under.
    #[must_use]
    pub fn new(prefix: MountPrefix, router: Router) -> Self {
        Self { prefix, router }
    }

    /// Returns the prefix the router is served under.
    #[must_use]
    pub fn prefix(&self) -> &MountPrefix {
        &self.prefix
    }

    pub(crate) fn into_parts(self) -> (MountPrefix, Router) {
        (self.prefix, self.router)
    }
}

/// A set of route mounts the host refused to serve.
///
/// Every variant is raised before the listener binds and before any worker
/// starts.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RouteMountError {
    /// Two mounts claim overlapping paths.
    #[non_exhaustive]
    Overlap {
        /// The earlier mount's prefix.
        first: MountPrefix,
        /// The later mount's prefix.
        second: MountPrefix,
    },
    /// A mount overlaps the host status path.
    #[non_exhaustive]
    StatusPath {
        /// The mount's prefix.
        prefix: MountPrefix,
        /// The configured status path.
        status_path: String,
    },
    /// Axum panicked while nesting the mount's router.
    #[non_exhaustive]
    Nesting {
        /// The mount's prefix.
        prefix: MountPrefix,
        /// The text of axum's panic.
        message: String,
    },
}

impl RouteMountError {
    /// Returns a stable reason code for the failure category.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Overlap { .. } => "route_mount.overlap",
            Self::StatusPath { .. } => "route_mount.status_path",
            Self::Nesting { .. } => "route_mount.nesting",
        }
    }
}

impl fmt::Display for RouteMountError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overlap { first, second } => write!(
                formatter,
                "route mount {first} overlaps route mount {second}"
            ),
            Self::StatusPath {
                prefix,
                status_path,
            } => write!(
                formatter,
                "route mount {prefix} overlaps the host status path {status_path}"
            ),
            Self::Nesting { prefix, message } => {
                write!(
                    formatter,
                    "route mount {prefix} cannot be nested: {message}"
                )
            }
        }
    }
}

impl Error for RouteMountError {}

/// Refuses a mount set that would make the host panic or shadow its own routes.
///
/// Runs the three checks in a fixed order: whole-segment overlap between
/// mounts, overlap with the status path, then a dry-run nest.
pub(crate) fn validate_mounts(
    mounts: &[RouteMount],
    status_path: Option<&str>,
) -> Result<(), RouteMountError> {
    check_overlaps(mounts)?;
    check_status_path(mounts, status_path)?;

    check_nesting(mounts)
}

fn check_overlaps(mounts: &[RouteMount]) -> Result<(), RouteMountError> {
    for (index, first) in mounts.iter().enumerate() {
        for second in &mounts[index + 1..] {
            if first.prefix.overlaps(second.prefix.as_str()) {
                return Err(RouteMountError::Overlap {
                    first: first.prefix.clone(),
                    second: second.prefix.clone(),
                });
            }
        }
    }

    Ok(())
}

fn check_status_path(
    mounts: &[RouteMount],
    status_path: Option<&str>,
) -> Result<(), RouteMountError> {
    let Some(status_path) = status_path else {
        return Ok(());
    };

    match mounts
        .iter()
        .find(|mount| mount.prefix.overlaps(status_path))
    {
        Some(mount) => Err(RouteMountError::StatusPath {
            prefix: mount.prefix.clone(),
            status_path: status_path.to_string(),
        }),
        None => Ok(()),
    }
}

/// Nests every mount into a scratch router, catching axum's panic.
///
/// Axum reports a route conflict or a path it refuses by panicking inside
/// `Router::nest`. Doing that here, before any worker exists, turns the panic
/// into a typed error. Under `panic = "abort"` a panic cannot be caught, so the
/// process aborts instead.
fn check_nesting(mounts: &[RouteMount]) -> Result<(), RouteMountError> {
    let mut scratch = Router::new();

    for mount in mounts {
        let nested = catch_unwind(AssertUnwindSafe(|| {
            scratch.nest(mount.prefix.as_str(), mount.router.clone())
        }));

        scratch = match nested {
            Ok(router) => router,
            Err(payload) => {
                return Err(RouteMountError::Nesting {
                    prefix: mount.prefix.clone(),
                    message: panic_message(payload),
                });
            }
        };
    }

    Ok(())
}

pub(crate) fn panic_message(payload: Box<dyn Any + Send>) -> String {
    let payload = match payload.downcast::<String>() {
        Ok(message) => return *message,
        Err(payload) => payload,
    };

    match payload.downcast::<&'static str>() {
        Ok(message) => (*message).to_string(),
        Err(_) => "the panic payload was not text".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::get;

    use super::*;

    fn mount(prefix: &str) -> RouteMount {
        RouteMount::new(
            MountPrefix::new(prefix).expect("test prefix is valid"),
            Router::new().route("/x", get(|| async { "x" })),
        )
    }

    fn prefix_error(prefix: &str) -> MountPrefixError {
        MountPrefix::new(prefix).expect_err("prefix must be refused")
    }

    #[test]
    fn prefixes_built_from_unreserved_segments_are_accepted() {
        for prefix in [
            "/a",
            "/alpha",
            "/a-b_c",
            "/a.b~c",
            "/a/b/c",
            "/v1.2/API/x9",
            "/_ripht",
        ] {
            let accepted = MountPrefix::new(prefix).expect(prefix);

            assert_eq!(accepted.as_str(), prefix);
            assert_eq!(accepted.to_string(), prefix);
        }
    }

    #[test]
    fn structural_mistakes_name_the_rule_they_break() {
        assert!(matches!(
            prefix_error(""),
            MountPrefixError::MissingLeadingSlash { .. }
        ));
        assert!(matches!(
            prefix_error("alpha"),
            MountPrefixError::MissingLeadingSlash { .. }
        ));
        assert!(matches!(
            prefix_error("/"),
            MountPrefixError::NoSegment { .. }
        ));
        assert!(matches!(
            prefix_error("/alpha/"),
            MountPrefixError::TrailingSlash { .. }
        ));
        assert!(matches!(
            prefix_error("/a//b"),
            MountPrefixError::EmptySegment { .. }
        ));
    }

    #[test]
    fn dot_and_double_dot_segments_are_refused_wherever_they_appear() {
        for prefix in ["/.", "/..", "/a/./b", "/a/../b", "/a/..", "/./a", "/../a"] {
            assert_eq!(
                prefix_error(prefix),
                MountPrefixError::DotSegment {
                    prefix: prefix.to_string(),
                },
                "{prefix:?}"
            );
        }
    }

    #[test]
    fn dots_inside_a_longer_segment_stay_valid() {
        for prefix in [
            "/.well-known",
            "/a..b",
            "/v1.2",
            "/...",
            "/a./.b",
            "/..a/b..",
        ] {
            assert_eq!(MountPrefix::new(prefix).expect(prefix).as_str(), prefix);
        }
    }

    #[test]
    fn every_character_outside_the_unreserved_set_is_refused() {
        for (prefix, character) in [
            ("/{id}", '{'),
            ("/a}", '}'),
            ("/a/*", '*'),
            ("/:tenant", ':'),
            ("/a/:id", ':'),
            ("/a?b", '?'),
            ("/a#b", '#'),
            ("/a%2Fb", '%'),
            ("/a b", ' '),
            ("/a\tb", '\t'),
            ("/a\nb", '\n'),
            ("/a\0b", '\0'),
            ("/a\u{7f}b", '\u{7f}'),
            ("/ünï", 'ü'),
            ("/日本", '日'),
            ("/a\\b", '\\'),
            ("/a@b", '@'),
        ] {
            assert_eq!(
                prefix_error(prefix),
                MountPrefixError::InvalidCharacter {
                    prefix: prefix.to_string(),
                    character,
                },
                "{prefix:?}"
            );
        }
    }

    #[test]
    fn prefix_errors_carry_the_text_a_reason_and_a_code() {
        let error = prefix_error("/a b");

        assert_eq!(error.prefix(), "/a b");
        assert_eq!(error.code(), "mount_prefix.invalid_character");
        assert!(error.reason().contains("A-Z"));
        assert_eq!(
            error.to_string(),
            "mount prefix \"/a b\" is invalid: a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/' (found ' ')"
        );
        assert_eq!(prefix_error("/").code(), "mount_prefix.no_segment");
    }

    #[test]
    fn overlap_is_equality_or_whole_leading_segments() {
        let api = MountPrefix::new("/api").expect("prefix");

        assert!(api.overlaps("/api"));
        assert!(api.overlaps("/api/v1"));
        assert!(api.overlaps("/api/v1/users"));
        assert!(!api.overlaps("/api-v2"));
        assert!(!api.overlaps("/ap"));
        assert!(!api.overlaps("/apiary"));
        assert!(!api.overlaps("/other"));

        let deep = MountPrefix::new("/api/v1").expect("prefix");

        assert!(deep.overlaps("/api"));
        assert!(!deep.overlaps("/api/v2"));
        assert!(!deep.overlaps("/api-v1"));
    }

    #[test]
    fn overlap_treats_text_that_is_not_an_absolute_path_as_no_overlap() {
        let api = MountPrefix::new("/api").expect("prefix");

        assert!(!api.overlaps(""));
        assert!(!api.overlaps("/"));
        assert!(!api.overlaps("api"));
        assert!(!api.overlaps("api/v1"));
    }

    #[test]
    fn a_prefix_under_the_root_overlaps_only_an_equal_or_nested_path() {
        let api = MountPrefix::new("/api").expect("prefix");
        let deep = MountPrefix::new("/a/b/c").expect("prefix");

        assert!(api.overlaps("/api"));
        assert!(deep.overlaps("/a"));
        assert!(deep.overlaps("/a/b"));
        assert!(deep.overlaps("/a/b/c/d"));
        assert!(!deep.overlaps("/a/c"));
        assert!(!deep.overlaps("/"));
    }

    #[test]
    fn a_mount_set_of_distinct_prefixes_is_accepted() {
        let mounts = [
            mount("/alpha"),
            mount("/beta"),
            mount("/api"),
            mount("/api-v2"),
        ];

        assert_eq!(validate_mounts(&mounts, Some("/_ripht/status")), Ok(()));
    }

    #[test]
    fn overlapping_mounts_are_refused_in_registration_order() {
        for (first, second) in [
            ("/shared", "/shared"),
            ("/api", "/api/v1"),
            ("/api/v1", "/api"),
        ] {
            let error = validate_mounts(&[mount(first), mount(second)], None)
                .expect_err("overlap must be refused");

            assert_eq!(error.code(), "route_mount.overlap");
            assert_eq!(
                error,
                RouteMountError::Overlap {
                    first: MountPrefix::new(first).expect("prefix"),
                    second: MountPrefix::new(second).expect("prefix"),
                }
            );
        }
    }

    #[test]
    fn a_mount_that_overlaps_the_status_path_is_refused() {
        for prefix in ["/_ripht", "/_ripht/status", "/_ripht/status/deep"] {
            let error = validate_mounts(&[mount(prefix)], Some("/_ripht/status"))
                .expect_err("status overlap must be refused");

            assert_eq!(error.code(), "route_mount.status_path", "{prefix}");
        }

        assert_eq!(
            validate_mounts(&[mount("/_ripht-extra")], Some("/_ripht/status")),
            Ok(())
        );
        assert_eq!(validate_mounts(&[mount("/_ripht")], None), Ok(()));
    }

    #[test]
    fn a_router_axum_cannot_nest_is_a_typed_error_with_the_panic_text() {
        let legacy = Router::new()
            .without_v07_checks()
            .route("/:id", get(|| async { "x" }));
        let mounts = [
            mount("/fine"),
            RouteMount::new(MountPrefix::new("/legacy").expect("prefix"), legacy),
        ];

        let error = validate_mounts(&mounts, None).expect_err("nesting must be refused");

        assert_eq!(error.code(), "route_mount.nesting");
        match error {
            RouteMountError::Nesting { prefix, message } => {
                assert_eq!(prefix.as_str(), "/legacy");
                assert!(message.contains("must not start with `:`"), "{message}");
            }
            other => panic!("expected a nesting error, got {other:?}"),
        }
    }

    #[test]
    fn every_prefix_error_has_a_code_a_reason_and_a_display() {
        let cases = [
            (
                prefix_error("alpha"),
                "mount_prefix.missing_leading_slash",
                "a mount prefix must start with '/'",
                r#"mount prefix "alpha" is invalid: a mount prefix must start with '/'"#,
            ),
            (
                prefix_error("/"),
                "mount_prefix.no_segment",
                "a mount prefix must name at least one segment",
                r#"mount prefix "/" is invalid: a mount prefix must name at least one segment"#,
            ),
            (
                prefix_error("/a/"),
                "mount_prefix.trailing_slash",
                "a mount prefix must not end with '/'",
                r#"mount prefix "/a/" is invalid: a mount prefix must not end with '/'"#,
            ),
            (
                prefix_error("/a//b"),
                "mount_prefix.empty_segment",
                "a mount prefix must not contain an empty segment",
                r#"mount prefix "/a//b" is invalid: a mount prefix must not contain an empty segment"#,
            ),
            (
                prefix_error("/a/../b"),
                "mount_prefix.dot_segment",
                "a mount prefix must not contain a '.' or '..' segment",
                r#"mount prefix "/a/../b" is invalid: a mount prefix must not contain a '.' or '..' segment"#,
            ),
            (
                prefix_error("/a?b"),
                "mount_prefix.invalid_character",
                "a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/'",
                r#"mount prefix "/a?b" is invalid: a mount prefix may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/' (found '?')"#,
            ),
        ];

        for (error, code, reason, display) in cases {
            assert_eq!(error.code(), code);
            assert_eq!(error.reason(), reason);
            assert_eq!(error.to_string(), display);
        }
    }

    #[test]
    fn every_route_mount_error_has_a_code_and_a_display() {
        let api = MountPrefix::new("/api").expect("prefix");
        let versioned = MountPrefix::new("/api/v1").expect("prefix");
        let cases = [
            (
                RouteMountError::Overlap {
                    first: api.clone(),
                    second: versioned,
                },
                "route_mount.overlap",
                "route mount /api overlaps route mount /api/v1",
            ),
            (
                RouteMountError::StatusPath {
                    prefix: api.clone(),
                    status_path: "/api/status".to_string(),
                },
                "route_mount.status_path",
                "route mount /api overlaps the host status path /api/status",
            ),
            (
                RouteMountError::Nesting {
                    prefix: api,
                    message: "axum refused".to_string(),
                },
                "route_mount.nesting",
                "route mount /api cannot be nested: axum refused",
            ),
        ];

        for (error, code, display) in cases {
            assert_eq!(error.code(), code);
            assert_eq!(error.to_string(), display);
        }
    }

    #[test]
    fn a_panic_payload_becomes_text_whatever_type_carried_it() {
        assert_eq!(panic_message(Box::new("a literal")), "a literal");
        assert_eq!(
            panic_message(Box::new(String::from("a formatted message"))),
            "a formatted message"
        );
        assert_eq!(
            panic_message(Box::new(42_u32)),
            "the panic payload was not text"
        );
    }
}
