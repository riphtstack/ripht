//! A `--json` document carries the identity of the schema it follows, so a tool
//! consuming it can tell which shape it received and anyone changing a schema
//! can tell whether the change is one a consumer would notice.
//!
//! This crate holds only the *type*. The registry of concrete schema names a
//! tool emits — `doctor`, `build`, and the rest — is that tool's own data, not
//! the render engine's, so each consumer declares its own constants. Names are
//! conventionally dotted and stable; the version moves only when the shape
//! changes in a way a consumer would notice, never for wording or a new
//! optional field.

/// The identity of one machine-readable schema: a stable name and a version.
///
/// Declare your tool's schemas as `const` values and return them from
/// [`Project::schema`](crate::Project::schema).
///
/// # Examples
///
/// ```rust
/// use ripht_console::schema::Schema;
///
/// const STATUS_SCHEMA: Schema = Schema::new("mytool.status", 1);
/// assert_eq!(STATUS_SCHEMA.name, "mytool.status");
/// assert_eq!(STATUS_SCHEMA.version, 1);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Schema {
    /// The dotted, stable schema name (for example `"ripht.doctor"`).
    pub name: &'static str,
    /// The version, bumped only on a consumer-visible shape change.
    pub version: u32,
}

impl Schema {
    /// A schema identity. `const` so a consumer can declare its schemas as
    /// constants.
    pub const fn new(name: &'static str, version: u32) -> Self {
        Self { name, version }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version of zero reads as "unversioned"; a real schema carries a real
    /// version, and `document` stamps whatever the consumer declares.
    #[test]
    fn a_schema_carries_its_name_and_version() {
        const CONFIG: Schema = Schema::new("ripht.config", 2);

        assert_eq!(CONFIG.name, "ripht.config");
        assert_eq!(CONFIG.version, 2);
    }
}
