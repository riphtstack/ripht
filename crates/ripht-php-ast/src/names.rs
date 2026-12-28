//! Names as PHP resolves them from a file's `namespace` and `use` lines.

use std::collections::BTreeMap;

use mago_syntax::cst::{Identifier, LocalIdentifier, Statement, UseItem, UseItems};

/// The names in force after a `namespace` line, or in a file without one.
#[derive(Default)]
pub(crate) struct Names {
    pub(crate) namespace: Option<String>,
    /// Imported classes by lowercase alias, because PHP ignores the letter case of class names.
    imports: BTreeMap<String, String>,
}

impl Names {
    pub(crate) fn new(namespace: Option<String>, statements: &[Statement<'_>]) -> Self {
        let mut names = Self {
            namespace,
            imports: BTreeMap::new(),
        };
        for statement in statements {
            if let Statement::Use(statement) = statement {
                names.import(&statement.items);
            }
        }

        names
    }

    /// The full name of a class, function or constant declared here as `name`.
    pub(crate) fn declared(&self, name: &str) -> String {
        match self.namespace.as_deref() {
            Some(namespace) if !namespace.is_empty() => format!("{namespace}\\{name}"),
            _ => name.to_string(),
        }
    }

    /// The full name of the class written as `identifier`.
    pub(crate) fn class(&self, identifier: &Identifier<'_>) -> String {
        let name = identifier_name(identifier);
        if let Some(name) = name.strip_prefix('\\') {
            return name.to_string();
        }

        match name.split_once('\\') {
            Some((head, tail)) if head.eq_ignore_ascii_case("namespace") => self.declared(tail),
            Some((head, tail)) => match self.imported(head) {
                Some(imported) => format!("{imported}\\{tail}"),
                None => self.declared(&name),
            },
            None => match self.imported(&name) {
                Some(imported) => imported.clone(),
                None => self.declared(&name),
            },
        }
    }

    fn imported(&self, alias: &str) -> Option<&String> {
        self.imports.get(&alias.to_ascii_lowercase())
    }

    fn import(&mut self, items: &UseItems<'_>) {
        match items {
            UseItems::Sequence(sequence) => {
                for item in &sequence.items {
                    self.import_class(None, item);
                }
            }
            UseItems::MixedList(list) => {
                let prefix = identifier_name(&list.namespace);
                for item in &list.items {
                    if item.r#type.is_none() {
                        self.import_class(Some(&prefix), &item.item);
                    }
                }
            }
            // `use function` and `use const` name no class.
            UseItems::TypedSequence(_) | UseItems::TypedList(_) => {}
        }
    }

    fn import_class(&mut self, prefix: Option<&str>, item: &UseItem<'_>) {
        let name = identifier_name(&item.name);
        let class = match prefix {
            Some(prefix) => format!("{prefix}\\{name}"),
            None => name,
        };
        let class = class.trim_start_matches('\\');
        let alias = match &item.alias {
            Some(alias) => local_name(&alias.identifier),
            None => short_name(class).to_string(),
        };

        self.imports
            .insert(alias.to_ascii_lowercase(), class.to_string());
    }
}

/// The part of `name` after its last `\`.
pub(crate) fn short_name(name: &str) -> &str {
    name.rsplit('\\').next().unwrap_or(name)
}

pub(crate) fn member_name(declaring_type: &str, name: &str) -> String {
    format!("{declaring_type}::{name}")
}

pub(crate) fn local_name(identifier: &LocalIdentifier<'_>) -> String {
    String::from_utf8_lossy(identifier.value).into_owned()
}

pub(crate) fn identifier_name(identifier: &Identifier<'_>) -> String {
    String::from_utf8_lossy(identifier.value()).into_owned()
}
