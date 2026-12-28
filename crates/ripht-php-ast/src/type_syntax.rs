//! The parts that classes, interfaces, traits and enums share in the syntax tree.

use mago_span::{HasSpan, Span};
use mago_syntax::cst::{
    AnonymousClass, AttributeList, Class, ClassLikeMember, DirectVariable, Enum, Extends, Hint,
    Identifier, Implements, Interface, Modifier, Property, Trait,
};
use mago_syntax_core::cst::Sequence;

use super::names::{Names, local_name, short_name};
use super::records::{PropertyShape, TypeKind};

/// A class, interface, trait or enum.
pub(crate) struct TypeSyntax<'ast, 'arena> {
    pub(crate) kind: TypeKind,
    pub(crate) name: String,
    pub(crate) fqn: String,
    pub(crate) span: Span,
    pub(crate) name_span: Span,
    pub(crate) modifiers: &'ast [Modifier<'arena>],
    pub(crate) extends: Option<&'ast Extends<'arena>>,
    pub(crate) implements: Option<&'ast Implements<'arena>>,
    pub(crate) attribute_lists: &'ast [AttributeList<'arena>],
    pub(crate) members: &'ast [ClassLikeMember<'arena>],
}

impl<'ast, 'arena> TypeSyntax<'ast, 'arena> {
    pub(crate) fn class(class: &'ast Class<'arena>, names: &Names) -> Self {
        let name = local_name(&class.name);

        Self {
            kind: TypeKind::Class,
            fqn: names.declared(&name),
            name,
            span: class.span(),
            name_span: class.name.span(),
            modifiers: class.modifiers.as_slice(),
            extends: class.extends.as_ref(),
            implements: class.implements.as_ref(),
            attribute_lists: class.attribute_lists.as_slice(),
            members: class.members.as_slice(),
        }
    }

    /// PHP names an anonymous class after its parent or, without one, its first interface.
    pub(crate) fn anonymous_class(class: &'ast AnonymousClass<'arena>, names: &Names) -> Self {
        let related = class
            .extends
            .as_ref()
            .and_then(|extends| extends.types.first())
            .or_else(|| class.implements.as_ref()?.types.first())
            .map_or_else(|| "class".to_string(), |related| names.class(related));
        let fqn = format!("{related}@anonymous");

        Self {
            kind: TypeKind::Class,
            name: short_name(&fqn).to_string(),
            fqn,
            span: class.span(),
            name_span: class.class.span(),
            modifiers: class.modifiers.as_slice(),
            extends: class.extends.as_ref(),
            implements: class.implements.as_ref(),
            attribute_lists: class.attribute_lists.as_slice(),
            members: class.members.as_slice(),
        }
    }

    pub(crate) fn interface(interface: &'ast Interface<'arena>, names: &Names) -> Self {
        let name = local_name(&interface.name);

        Self {
            kind: TypeKind::Interface,
            fqn: names.declared(&name),
            name,
            span: interface.span(),
            name_span: interface.name.span(),
            modifiers: &[],
            extends: interface.extends.as_ref(),
            implements: None,
            attribute_lists: interface.attribute_lists.as_slice(),
            members: interface.members.as_slice(),
        }
    }

    pub(crate) fn r#trait(r#trait: &'ast Trait<'arena>, names: &Names) -> Self {
        let name = local_name(&r#trait.name);

        Self {
            kind: TypeKind::Trait,
            fqn: names.declared(&name),
            name,
            span: r#trait.span(),
            name_span: r#trait.name.span(),
            modifiers: &[],
            extends: None,
            implements: None,
            attribute_lists: r#trait.attribute_lists.as_slice(),
            members: r#trait.members.as_slice(),
        }
    }

    pub(crate) fn r#enum(r#enum: &'ast Enum<'arena>, names: &Names) -> Self {
        let name = local_name(&r#enum.name);

        Self {
            kind: TypeKind::Enum,
            fqn: names.declared(&name),
            name,
            span: r#enum.span(),
            name_span: r#enum.name.span(),
            modifiers: &[],
            extends: None,
            implements: r#enum.implements.as_ref(),
            attribute_lists: r#enum.attribute_lists.as_slice(),
            members: r#enum.members.as_slice(),
        }
    }

    pub(crate) fn parents(&self) -> impl Iterator<Item = &'ast Identifier<'arena>> {
        self.extends
            .into_iter()
            .flat_map(|extends| extends.types.iter())
    }

    pub(crate) fn interfaces(&self) -> impl Iterator<Item = &'ast Identifier<'arena>> {
        self.implements
            .into_iter()
            .flat_map(|implements| implements.types.iter())
    }
}

/// A property written in the body of a type or as a parameter of its constructor.
pub(crate) struct PropertySyntax<'ast, 'arena> {
    pub(crate) variable: &'ast DirectVariable<'arena>,
    pub(crate) span: Span,
    pub(crate) attribute_lists: &'ast [AttributeList<'arena>],
    pub(crate) modifiers: &'ast Sequence<'arena, Modifier<'arena>>,
    pub(crate) hint: Option<&'ast Hint<'arena>>,
    pub(crate) shape: PropertyShape,
}

impl<'ast, 'arena> PropertySyntax<'ast, 'arena> {
    /// Its name with the leading `$`.
    pub(crate) fn name(&self) -> String {
        String::from_utf8_lossy(self.variable.name).into_owned()
    }

    /// The properties `member` declares: one for each name in `public int $width, $height;` and
    /// one for each constructor parameter with a modifier or a hook.
    pub(crate) fn all_in(member: &'ast ClassLikeMember<'arena>) -> Vec<Self> {
        match member {
            ClassLikeMember::Property(Property::Plain(plain)) => plain
                .items
                .iter()
                .map(|item| Self {
                    variable: item.variable(),
                    span: item.span(),
                    attribute_lists: plain.attribute_lists.as_slice(),
                    modifiers: &plain.modifiers,
                    hint: plain.hint.as_ref(),
                    shape: PropertyShape::Plain,
                })
                .collect(),
            ClassLikeMember::Property(Property::Hooked(hooked)) => vec![Self {
                variable: hooked.item.variable(),
                span: hooked.item.span(),
                attribute_lists: hooked.attribute_lists.as_slice(),
                modifiers: &hooked.modifiers,
                hint: hooked.hint.as_ref(),
                shape: PropertyShape::Hooked,
            }],
            ClassLikeMember::Method(method) => method
                .parameter_list
                .parameters
                .iter()
                .filter(|parameter| parameter.is_promoted_property())
                .map(|parameter| Self {
                    variable: &parameter.variable,
                    span: parameter.span(),
                    attribute_lists: parameter.attribute_lists.as_slice(),
                    modifiers: &parameter.modifiers,
                    hint: parameter.hint.as_ref(),
                    shape: match parameter.hooks {
                        Some(_) => PropertyShape::Hooked,
                        None => PropertyShape::Plain,
                    },
                })
                .collect(),
            ClassLikeMember::TraitUse(_)
            | ClassLikeMember::Constant(_)
            | ClassLikeMember::EnumCase(_) => Vec::new(),
        }
    }
}
