//! A command writes the body; the schema name and version are stamped here so
//! no command can forget them and none can disagree about where they go.

use serde_json::{Map, Value};

use crate::Project;

/// The document a `--json` run emits.
///
/// `schema` and `schema_version` are stamped from [`Project::schema`] and cannot
/// be overwritten by keys in [`Project::json`], so a consumer always reads the
/// registered schema identity. If [`Project::json`] returns a non-object value
/// (such as an array), it is wrapped under `"data"`.
///
/// # Examples
///
/// ```rust
/// use ripht_console::Project;
/// use ripht_console::json;
/// use ripht_console::report::{Detail, Report};
/// use ripht_console::schema::Schema;
///
/// struct VersionInfo(&'static str);
///
/// impl Project for VersionInfo {
///     fn schema(&self) -> Schema {
///         Schema::new("mytool.version", 1)
///     }
///     fn human(&self, _detail: Detail) -> Report {
///         Report::new()
///     }
///     fn json(&self) -> serde_json::Value {
///         serde_json::json!({ "version": self.0 })
///     }
/// }
///
/// let doc = json::document(&VersionInfo("1.2.3"));
/// assert_eq!(doc["schema"], "mytool.version");
/// assert_eq!(doc["schema_version"], 1);
/// assert_eq!(doc["version"], "1.2.3");
/// ```
pub fn document(report: &dyn Project) -> Value {
    let schema = report.schema();
    let mut document = Map::new();

    document.insert("schema".into(), Value::String(schema.name.into()));
    document.insert("schema_version".into(), Value::from(schema.version));

    match report.json() {
        Value::Object(body) => {
            for (key, value) in body {
                if key == "schema" || key == "schema_version" {
                    continue;
                }

                document.insert(key, value);
            }
        }
        // A body that is not an object still has to be reachable, and nesting it
        // beats refusing to answer.
        other => {
            document.insert("data".into(), other);
        }
    }

    Value::Object(document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Detail, Report};
    use crate::schema::Schema;

    struct Fake(Value);

    impl Project for Fake {
        fn schema(&self) -> Schema {
            Schema::new("ripht.config", 1)
        }

        fn human(&self, _detail: Detail) -> Report {
            Report::new()
        }

        fn json(&self) -> Value {
            self.0.clone()
        }
    }

    #[test]
    fn every_document_names_its_schema_and_version() {
        let document = document(&Fake(serde_json::json!({ "listen": "127.0.0.1:8737" })));

        assert_eq!(document["schema"], "ripht.config");
        assert_eq!(document["schema_version"], 1);
        assert_eq!(document["listen"], "127.0.0.1:8737");
    }

    /// A body declaring its own version would let a command emit a schema
    /// the registry never registered.
    #[test]
    fn a_body_cannot_overwrite_the_registered_version() {
        let document = document(&Fake(serde_json::json!({ "schema_version": 99 })));

        assert_eq!(document["schema_version"], 1);
    }

    #[test]
    fn a_body_that_is_not_an_object_is_still_reachable() {
        let document = document(&Fake(serde_json::json!([1, 2, 3])));

        assert_eq!(document["schema"], "ripht.config");
        assert_eq!(document["data"], serde_json::json!([1, 2, 3]));
    }
}
