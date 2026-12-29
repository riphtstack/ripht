//! Filter matching logic for declaration, type, token, node, reference, and source-fact queries.

use std::collections::{BTreeMap, BTreeSet};

use mago_syntax::token::TokenKind;

use super::records::{
    CodeNodeRecord, DeclarationRecord, ReferenceRecord, SourceFactRecord, TypeRecord,
};
use super::request::{
    DeclarationQuery, NodeQuery, ReferenceQuery, SourceFactQuery, TokenQuery, TypeQuery,
};

impl DeclarationQuery {
    pub(crate) fn matches(&self, declaration: &DeclarationRecord) -> bool {
        self.kind.is_none_or(|kind| declaration.kind == kind)
            && self
                .name
                .as_deref()
                .is_none_or(|name| declaration.name == name)
            && self.fqn.as_deref().is_none_or(|fqn| declaration.fqn == fqn)
            && self.file.as_deref().is_none_or(|file| {
                declaration
                    .file
                    .as_deref()
                    .is_some_and(|declaration_file| declaration_file == file)
            })
    }
}

/// Types by full name in lowercase, because PHP ignores the letter case of class names.
pub(crate) type TypesByName<'a> = BTreeMap<String, &'a TypeRecord>;

fn lists_class(names: &[String], wanted: &str) -> bool {
    names.iter().any(|name| name.eq_ignore_ascii_case(wanted))
}

impl TypeQuery {
    pub(crate) fn matches(&self, record: &TypeRecord, types_by_name: &TypesByName<'_>) -> bool {
        self.kind.is_none_or(|kind| record.kind == kind)
            && self.name.as_deref().is_none_or(|name| record.name == name)
            && self.fqn.as_deref().is_none_or(|fqn| record.fqn == fqn)
            && self
                .namespace
                .as_deref()
                .is_none_or(|namespace| record.namespace.as_deref() == Some(namespace))
            && self.file.as_deref().is_none_or(|file| {
                record
                    .file
                    .as_deref()
                    .is_some_and(|record_file| record_file == file)
            })
            && self
                .is_abstract
                .is_none_or(|is_abstract| record.is_abstract == is_abstract)
            && self
                .is_final
                .is_none_or(|is_final| record.is_final == is_final)
            && self
                .is_readonly
                .is_none_or(|is_readonly| record.is_readonly == is_readonly)
            && self
                .extends
                .as_deref()
                .is_none_or(|extends| lists_class(&record.extends, extends))
            && self
                .implements
                .as_deref()
                .is_none_or(|interface| type_reaches(record, interface, types_by_name))
            && self
                .trait_name
                .as_deref()
                .is_none_or(|r#trait| lists_class(&record.traits, r#trait))
            && self
                .attribute
                .as_deref()
                .is_none_or(|attribute| lists_class(&record.attributes, attribute))
            && self.method.as_deref().is_none_or(|method| {
                record
                    .methods
                    .iter()
                    .any(|record_method| record_method == method)
            })
            && self.property.as_deref().is_none_or(|property| {
                record
                    .properties
                    .iter()
                    .any(|record_property| record_property == property)
            })
            && self.constant.as_deref().is_none_or(|constant| {
                record
                    .constants
                    .iter()
                    .any(|record_constant| record_constant == constant)
            })
    }
}

fn type_reaches(record: &TypeRecord, target: &str, types_by_name: &TypesByName<'_>) -> bool {
    reaches_any(
        record.implements.iter().chain(record.extends.iter()),
        target,
        types_by_name,
        &mut BTreeSet::new(),
    )
}

fn reaches_any<'a>(
    type_names: impl Iterator<Item = &'a String>,
    target: &str,
    types_by_name: &TypesByName<'_>,
    seen: &mut BTreeSet<String>,
) -> bool {
    for type_name in type_names {
        if type_name.eq_ignore_ascii_case(target) {
            return true;
        }

        let key = type_name.to_ascii_lowercase();
        let related = types_by_name.get(&key).copied();

        if seen.insert(key)
            && related.is_some_and(|related| {
                reaches_any(
                    related.implements.iter().chain(related.extends.iter()),
                    target,
                    types_by_name,
                    seen,
                )
            })
        {
            return true;
        }
    }

    false
}

impl TokenQuery {
    /// `file` is not compared here: it decides which files are read.
    pub(crate) fn matches(&self, kind: TokenKind, text: &str) -> bool {
        self.text.as_deref().is_none_or(|wanted| wanted == text)
            && self
                .kind
                .as_deref()
                .is_none_or(|wanted| wanted == kind.to_string())
    }
}

impl NodeQuery {
    pub(crate) fn matches(&self, node: &CodeNodeRecord) -> bool {
        self.kind.is_none_or(|kind| node.kind == kind)
            && self.name.as_deref().is_none_or(|name| {
                node.name
                    .as_deref()
                    .is_some_and(|node_name| node_name == name)
            })
            && self.context.as_deref().is_none_or(|context| {
                node.context
                    .as_deref()
                    .is_some_and(|node_context| node_context == context)
            })
            && self.file.as_deref().is_none_or(|file| {
                node.file
                    .as_deref()
                    .is_some_and(|node_file| node_file == file)
            })
    }
}

impl ReferenceQuery {
    pub(crate) fn matches(&self, reference: &ReferenceRecord) -> bool {
        self.kind.is_none_or(|kind| reference.kind == kind)
            && self
                .name
                .as_deref()
                .is_none_or(|name| reference.name == name)
            && self.receiver.as_deref().is_none_or(|receiver| {
                reference
                    .receiver
                    .as_deref()
                    .is_some_and(|reference_receiver| reference_receiver == receiver)
            })
            && self.context.as_deref().is_none_or(|context| {
                reference
                    .context
                    .as_deref()
                    .is_some_and(|reference_context| reference_context == context)
            })
            && self.file.as_deref().is_none_or(|file| {
                reference
                    .file
                    .as_deref()
                    .is_some_and(|reference_file| reference_file == file)
            })
    }
}

impl SourceFactQuery {
    pub(crate) fn matches(&self, fact: &SourceFactRecord) -> bool {
        self.kind.is_none_or(|kind| fact.kind == kind)
            && self.name.as_deref().is_none_or(|name| fact.name == name)
            && self
                .target_kind
                .is_none_or(|target_kind| fact.target_kind == target_kind)
            && self
                .target_name
                .as_deref()
                .is_none_or(|target_name| fact.target_name == target_name)
            && self.declaring_type.as_deref().is_none_or(|declaring_type| {
                fact.declaring_type
                    .as_deref()
                    .is_some_and(|fact_declaring_type| fact_declaring_type == declaring_type)
            })
            && self.file.as_deref().is_none_or(|file| {
                fact.file
                    .as_deref()
                    .is_some_and(|fact_file| fact_file == file)
            })
    }
}
