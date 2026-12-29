//! Serving Rust axum routes beside your PHP application on the same listener.
//!
//! A [`RouteMount`] pairs a validated URL prefix ([`MountPrefix`]) with an
//! axum `Router`. Requests matching the prefix go directly to Rust; everything
//! else still routes to static files and PHP.
//! [`ServerBuilder::mount`](crate::ServerBuilder::mount) checks every mount for
//! overlaps and routing errors before binding the listener or starting any PHP
//! worker.

use std::any::Any;
use std::error::Error;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use axum::Router;

/// Validated URL path prefix under which a [`RouteMount`] is served (for example `"/healthz"` or `"/api/v1"`).
///
/// Rules enforced at construction:
///
/// - Must start with `/` and include at least one path segment (`"/"` is rejected).
/// - No trailing `/` and no empty `//` segments.
/// - No `.` or `..` segments (dots inside longer names like `"/v1.2"` or `"/.well-known"` are allowed).
/// - Only RFC 3986 unreserved ASCII characters (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`) and `/`.
///   Router wildcards/params (`{`, `}`, `*`, `:`), queries (`?`), fragments (`#`),
///   percent-escapes (`%`), whitespace, and non-ASCII characters are rejected.
///
/// # Examples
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
    /// it starts with `/`; any other text returns `false`, the empty string
    /// included. The root `/` is an absolute path that overlaps only an equal
    /// prefix, and no prefix equals it, so it returns `false` too.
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
            Self::MissingLeadingSlash { .. } => "mount_prefix_missing_leading_slash",
            Self::NoSegment { .. } => "mount_prefix_no_segment",
            Self::TrailingSlash { .. } => "mount_prefix_trailing_slash",
            Self::EmptySegment { .. } => "mount_prefix_empty_segment",
            Self::DotSegment { .. } => "mount_prefix_dot_segment",
            Self::InvalidCharacter { .. } => "mount_prefix_invalid_character",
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
            Self::Overlap { .. } => "route_mount_overlap",
            Self::StatusPath { .. } => "route_mount_status_path",
            Self::Nesting { .. } => "route_mount_nesting",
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
pub(crate) fn ensure_valid_mounts(
    mounts: &[RouteMount],
    status_path: Option<&str>,
) -> Result<(), RouteMountError> {
    ensure_no_overlaps(mounts)?;
    ensure_no_status_path_overlap(mounts, status_path)?;

    ensure_nestable(mounts)
}

fn ensure_no_overlaps(mounts: &[RouteMount]) -> Result<(), RouteMountError> {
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

fn ensure_no_status_path_overlap(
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
fn ensure_nestable(mounts: &[RouteMount]) -> Result<(), RouteMountError> {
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
            "/.well-known",
            "/a..b",
            "/...",
            "/a./.b",
            "/..a/b..",
        ] {
            let accepted = MountPrefix::new(prefix).expect(prefix);

            assert_eq!(accepted.as_str(), prefix);
            assert_eq!(accepted.to_string(), prefix);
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
    fn overlap_is_equality_or_whole_leading_segments() {
        for (prefix, path, overlaps) in [
            ("/api", "/api", true),
            ("/api", "/api/v1", true),
            ("/api/v1", "/api", true),
            ("/a/b/c", "/a", true),
            ("/a/b/c", "/a/b/c/d", true),
            ("/a/b/c", "/a/c", false),
            ("/api", "/api-v2", false),
            ("/api", "/ap", false),
            ("/api/v1", "/api-v1", false),
            ("/api", "/", false),
            ("/api", "", false),
            ("/api", "api/v1", false),
        ] {
            let prefix = MountPrefix::new(prefix).expect("prefix");

            assert_eq!(prefix.overlaps(path), overlaps, "{prefix} {path:?}");
        }
    }

    #[test]
    fn overlapping_mounts_are_refused_in_registration_order() {
        for (first, second) in [
            ("/shared", "/shared"),
            ("/api", "/api/v1"),
            ("/api/v1", "/api"),
        ] {
            let error = ensure_valid_mounts(&[mount(first), mount(second)], None)
                .expect_err("overlap must be refused");

            assert_eq!(error.code(), "route_mount_overlap");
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
            let error = ensure_valid_mounts(&[mount(prefix)], Some("/_ripht/status"))
                .expect_err("status overlap must be refused");

            assert_eq!(error.code(), "route_mount_status_path", "{prefix}");
        }

        assert_eq!(
            ensure_valid_mounts(&[mount("/_ripht-extra")], Some("/_ripht/status")),
            Ok(())
        );
        assert_eq!(ensure_valid_mounts(&[mount("/_ripht")], None), Ok(()));
    }

    #[test]
    fn a_malformed_prefix_is_refused_with_the_rule_it_breaks() {
        for (prefix, code, reason) in [
            (
                "",
                "mount_prefix_missing_leading_slash",
                "must start with '/'",
            ),
            (
                "alpha",
                "mount_prefix_missing_leading_slash",
                "must start with '/'",
            ),
            (
                "/",
                "mount_prefix_no_segment",
                "must name at least one segment",
            ),
            (
                "/a/",
                "mount_prefix_trailing_slash",
                "must not end with '/'",
            ),
            (
                "/a//b",
                "mount_prefix_empty_segment",
                "must not contain an empty segment",
            ),
            (
                "/.",
                "mount_prefix_dot_segment",
                "must not contain a '.' or '..' segment",
            ),
            (
                "/a/./b",
                "mount_prefix_dot_segment",
                "must not contain a '.' or '..' segment",
            ),
            (
                "/a/..",
                "mount_prefix_dot_segment",
                "must not contain a '.' or '..' segment",
            ),
            (
                "/../a",
                "mount_prefix_dot_segment",
                "must not contain a '.' or '..' segment",
            ),
            (
                "/a?b",
                "mount_prefix_invalid_character",
                "may contain only A-Z, a-z, 0-9, '-', '.', '_', '~', and '/' (found '?')",
            ),
        ] {
            let error = prefix_error(prefix);

            assert_eq!(error.code(), code, "{prefix:?}");
            assert_eq!(
                error.to_string(),
                format!("mount prefix {prefix:?} is invalid: a mount prefix {reason}")
            );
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
