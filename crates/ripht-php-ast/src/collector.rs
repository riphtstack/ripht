//! Collects declarations, types, facts, syntax nodes and references in one walk over a file, at
//! any depth.

use std::collections::{BTreeMap, BTreeSet};

use mago_span::{HasSpan, Span};
use mago_syntax::cst::{
    AnonymousClass, Class, ClassConstantAccess, ClassLikeConstantSelector, ClassLikeMember,
    ClassLikeMemberSelector, Constant, ConstantAccess, DirectVariable, Enum, Expression, Function,
    FunctionCall, FunctionPartialApplication, Interface, Method, MethodCall,
    MethodPartialApplication, Modifier, Namespace, NullSafeMethodCall, NullSafePropertyAccess,
    Program, PropertyAccess, PropertyItem, StaticMethodCall, StaticMethodPartialApplication,
    StaticPropertyAccess, Trait, Variable,
};
use mago_syntax::walker::{Walker, walk_program};

use super::names::{Names, identifier_name, local_name, member_name};
use super::records::{
    CodeNodeKind, CodeNodeRecord, DeclarationKind, DeclarationRecord, ReferenceKind,
    ReferenceRecord, SourceFactRecord, TypeRecord,
};
use super::source_facts::{self, FactCollector};
use super::type_syntax::{PropertySyntax, TypeSyntax};
use super::{AnalysisSource, SourceFactPolicy};

pub(crate) fn collect<'a>(
    source: &'a AnalysisSource,
    program: &Program<'_>,
    policy: &'a SourceFactPolicy,
) -> Collector<'a> {
    let statements = program.statements.as_slice();
    let names = Names::new(None, statements);
    let mut collector = Collector {
        source,
        policy,
        interface_tables: source_facts::interface_tables(&names, statements, policy),
        names,
        enclosing: Vec::new(),
        declarations: Vec::new(),
        types: Vec::new(),
        nodes: Vec::new(),
        references: Vec::new(),
        source_facts: Vec::new(),
    };

    walk_program(&SyntaxWalker, program, &mut collector);

    collector
}

pub(crate) struct Collector<'a> {
    source: &'a AnalysisSource,
    policy: &'a SourceFactPolicy,
    names: Names,
    /// The dispatch table properties each interface of the current namespace declares.
    interface_tables: BTreeMap<String, BTreeSet<String>>,
    /// The full names of the declarations around the current node, outermost first.
    enclosing: Vec<String>,
    pub(crate) declarations: Vec<DeclarationRecord>,
    pub(crate) types: Vec<TypeRecord>,
    pub(crate) nodes: Vec<CodeNodeRecord>,
    pub(crate) references: Vec<ReferenceRecord>,
    pub(crate) source_facts: Vec<SourceFactRecord>,
}

struct SyntaxWalker;

impl<'ast, 'arena, 'a> Walker<'ast, 'arena, Collector<'a>> for SyntaxWalker {
    fn walk_in_namespace(&self, namespace: &'ast Namespace<'arena>, collector: &mut Collector<'a>) {
        let statements = namespace.statements().as_slice();

        collector.names = Names::new(namespace.name.as_ref().map(identifier_name), statements);
        collector.interface_tables =
            source_facts::interface_tables(&collector.names, statements, collector.policy);
    }

    fn walk_in_class(&self, class: &'ast Class<'arena>, collector: &mut Collector<'a>) {
        collector.enter_type(TypeSyntax::class(class, &collector.names));
    }

    fn walk_out_class(&self, _class: &'ast Class<'arena>, collector: &mut Collector<'a>) {
        collector.enclosing.pop();
    }

    fn walk_anonymous_class(
        &self,
        class: &'ast AnonymousClass<'arena>,
        collector: &mut Collector<'a>,
    ) {
        // The constructor arguments are evaluated outside the class.
        if let Some(arguments) = &class.argument_list {
            self.walk_partial_argument_list(arguments, collector);
        }

        collector.enter_type(TypeSyntax::anonymous_class(class, &collector.names));

        for attribute_list in &class.attribute_lists {
            self.walk_attribute_list(attribute_list, collector);
        }

        for member in &class.members {
            self.walk_class_like_member(member, collector);
        }

        collector.enclosing.pop();
    }

    fn walk_in_interface(&self, interface: &'ast Interface<'arena>, collector: &mut Collector<'a>) {
        collector.enter_type(TypeSyntax::interface(interface, &collector.names));
    }

    fn walk_out_interface(
        &self,
        _interface: &'ast Interface<'arena>,
        collector: &mut Collector<'a>,
    ) {
        collector.enclosing.pop();
    }

    fn walk_in_trait(&self, r#trait: &'ast Trait<'arena>, collector: &mut Collector<'a>) {
        collector.enter_type(TypeSyntax::r#trait(r#trait, &collector.names));
    }

    fn walk_out_trait(&self, _trait: &'ast Trait<'arena>, collector: &mut Collector<'a>) {
        collector.enclosing.pop();
    }

    fn walk_in_enum(&self, r#enum: &'ast Enum<'arena>, collector: &mut Collector<'a>) {
        collector.enter_type(TypeSyntax::r#enum(r#enum, &collector.names));
    }

    fn walk_out_enum(&self, _enum: &'ast Enum<'arena>, collector: &mut Collector<'a>) {
        collector.enclosing.pop();
    }

    fn walk_in_constant(&self, constant: &'ast Constant<'arena>, collector: &mut Collector<'a>) {
        for item in &constant.items {
            collector.declarations.push(collector.declaration(
                DeclarationKind::Constant,
                local_name(&item.name),
                item.span(),
                item.name.span(),
            ));
        }
    }

    fn walk_in_function(&self, function: &'ast Function<'arena>, collector: &mut Collector<'a>) {
        let name = local_name(&function.name);
        let fqn = collector.names.declared(&name);

        collector.declarations.push(collector.declaration(
            DeclarationKind::Function,
            name.clone(),
            function.span(),
            function.name.span(),
        ));
        collector.facts().function(function, &fqn);
        collector.push_node(CodeNodeKind::Function, Some(name), function.span());
        collector.enclosing.push(fqn);
    }

    fn walk_out_function(&self, _function: &'ast Function<'arena>, collector: &mut Collector<'a>) {
        collector.enclosing.pop();
    }

    fn walk_in_method(&self, method: &'ast Method<'arena>, collector: &mut Collector<'a>) {
        let name = local_name(&method.name);
        let declaring_type = collector.enclosing().unwrap_or_default();
        let fqn = member_name(&declaring_type, &name);

        collector.push_node(CodeNodeKind::Method, Some(name), method.span());
        collector.enclosing.push(fqn);
    }

    fn walk_out_method(&self, _method: &'ast Method<'arena>, collector: &mut Collector<'a>) {
        collector.enclosing.pop();
    }

    /// The `$count` in `public int $count = 0;` is a property, not a variable.
    fn walk_property_item(&self, item: &'ast PropertyItem<'arena>, collector: &mut Collector<'a>) {
        if let PropertyItem::Concrete(item) = item {
            self.walk_expression(item.value, collector);
        }
    }

    fn walk_in_direct_variable(
        &self,
        variable: &'ast DirectVariable<'arena>,
        collector: &mut Collector<'a>,
    ) {
        let name = String::from_utf8_lossy(variable.name).into_owned();

        collector.push_reference(ReferenceKind::Variable, name, variable.span(), None);
    }

    fn walk_in_function_call(
        &self,
        call: &'ast FunctionCall<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = expression_identifier(call.function) {
            collector.push_reference(
                ReferenceKind::Function,
                name.clone(),
                call.function.span(),
                None,
            );
            collector.push_node(CodeNodeKind::FunctionCall, Some(name), call.span());
        }
    }

    fn walk_in_function_partial_application(
        &self,
        callable: &'ast FunctionPartialApplication<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = expression_identifier(callable.function) {
            collector.push_reference(
                ReferenceKind::Function,
                name,
                callable.function.span(),
                None,
            );
        }
    }

    fn walk_in_method_partial_application(
        &self,
        callable: &'ast MethodPartialApplication<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = member_selector_name(&callable.method) {
            collector.push_reference(
                ReferenceKind::Method,
                name,
                callable.method.span(),
                Some(callable.object.span()),
            );
        }
    }

    fn walk_in_static_method_partial_application(
        &self,
        callable: &'ast StaticMethodPartialApplication<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = member_selector_name(&callable.method) {
            collector.push_reference(
                ReferenceKind::StaticMethod,
                name,
                callable.method.span(),
                Some(callable.class.span()),
            );
        }
    }

    fn walk_in_method_call(&self, call: &'ast MethodCall<'arena>, collector: &mut Collector<'a>) {
        if let Some(name) = member_selector_name(&call.method) {
            collector.push_reference(
                ReferenceKind::Method,
                name.clone(),
                call.method.span(),
                Some(call.object.span()),
            );
            collector.push_node(CodeNodeKind::MethodCall, Some(name), call.span());
        }
    }

    fn walk_in_null_safe_method_call(
        &self,
        call: &'ast NullSafeMethodCall<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = member_selector_name(&call.method) {
            collector.push_reference(
                ReferenceKind::Method,
                name.clone(),
                call.method.span(),
                Some(call.object.span()),
            );
            collector.push_node(CodeNodeKind::NullSafeMethodCall, Some(name), call.span());
        }
    }

    fn walk_in_static_method_call(
        &self,
        call: &'ast StaticMethodCall<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = member_selector_name(&call.method) {
            collector.push_reference(
                ReferenceKind::StaticMethod,
                name.clone(),
                call.method.span(),
                Some(call.class.span()),
            );
            collector.push_node(CodeNodeKind::StaticMethodCall, Some(name), call.span());
        }
    }

    fn walk_in_constant_access(
        &self,
        access: &'ast ConstantAccess<'arena>,
        collector: &mut Collector<'a>,
    ) {
        let name = identifier_name(&access.name);

        collector.push_reference(ReferenceKind::Constant, name, access.span(), None);
    }

    fn walk_in_property_access(
        &self,
        access: &'ast PropertyAccess<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = member_selector_name(&access.property) {
            collector.push_reference(
                ReferenceKind::Property,
                name.clone(),
                access.property.span(),
                Some(access.object.span()),
            );
            collector.push_node(CodeNodeKind::PropertyAccess, Some(name), access.span());
        }
    }

    fn walk_in_null_safe_property_access(
        &self,
        access: &'ast NullSafePropertyAccess<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = member_selector_name(&access.property) {
            collector.push_reference(
                ReferenceKind::Property,
                name.clone(),
                access.property.span(),
                Some(access.object.span()),
            );
            collector.push_node(
                CodeNodeKind::NullSafePropertyAccess,
                Some(name),
                access.span(),
            );
        }
    }

    fn walk_static_property_access(
        &self,
        access: &'ast StaticPropertyAccess<'arena>,
        collector: &mut Collector<'a>,
    ) {
        let Variable::Direct(property) = &access.property else {
            self.walk_expression(access.class, collector);
            self.walk_variable(&access.property, collector);

            return;
        };
        let name = String::from_utf8_lossy(property.name)
            .trim_start_matches('$')
            .to_string();

        collector.push_reference(
            ReferenceKind::Property,
            name.clone(),
            property.span,
            Some(access.class.span()),
        );
        collector.push_node(
            CodeNodeKind::StaticPropertyAccess,
            Some(name),
            access.span(),
        );
        self.walk_expression(access.class, collector);
    }

    fn walk_in_class_constant_access(
        &self,
        access: &'ast ClassConstantAccess<'arena>,
        collector: &mut Collector<'a>,
    ) {
        if let Some(name) = class_constant_selector_name(&access.constant) {
            collector.push_reference(
                ReferenceKind::ClassConstant,
                name.clone(),
                access.constant.span(),
                Some(access.class.span()),
            );
            collector.push_node(CodeNodeKind::ClassConstantAccess, Some(name), access.span());
        }
    }
}

impl<'a> Collector<'a> {
    fn enclosing(&self) -> Option<String> {
        self.enclosing.last().cloned()
    }

    fn facts(&mut self) -> FactCollector<'_> {
        FactCollector {
            source: self.source,
            policy: self.policy,
            names: &self.names,
            interface_tables: &self.interface_tables,
            facts: &mut self.source_facts,
        }
    }

    fn enter_type(&mut self, syntax: TypeSyntax<'_, '_>) {
        self.declarations.push(DeclarationRecord {
            fqn: syntax.fqn.clone(),
            ..self.declaration(
                syntax.kind.declaration(),
                syntax.name.clone(),
                syntax.span,
                syntax.name_span,
            )
        });

        let mut record = self.type_record(&syntax);

        for member in syntax.members {
            self.collect_member(member, &mut record);
        }

        for names in [
            &mut record.traits,
            &mut record.attributes,
            &mut record.methods,
            &mut record.properties,
            &mut record.constants,
        ] {
            names.sort();
        }

        self.types.push(record);

        self.facts().r#type(&syntax);
        self.push_node(syntax.kind.node(), Some(syntax.name), syntax.span);
        self.enclosing.push(syntax.fqn);
    }

    /// The record of a type without its members.
    fn type_record(&self, syntax: &TypeSyntax<'_, '_>) -> TypeRecord {
        TypeRecord {
            kind: syntax.kind,
            name: syntax.name.clone(),
            namespace: self.names.namespace.clone(),
            fqn: syntax.fqn.clone(),
            span: self.source.map.span_record(syntax.span),
            name_span: self.source.map.span_record(syntax.name_span),
            is_abstract: syntax.modifiers.iter().any(Modifier::is_abstract),
            is_final: syntax.modifiers.iter().any(Modifier::is_final),
            is_readonly: syntax.modifiers.iter().any(Modifier::is_readonly),
            extends: syntax
                .parents()
                .map(|name| self.names.class(name))
                .collect(),
            implements: syntax
                .interfaces()
                .map(|name| self.names.class(name))
                .collect(),
            traits: Vec::new(),
            attributes: syntax
                .attribute_lists
                .iter()
                .flat_map(|list| list.attributes.iter())
                .map(|attribute| self.names.class(&attribute.name))
                .collect(),
            methods: Vec::new(),
            properties: Vec::new(),
            constants: Vec::new(),
            file: None,
        }
    }

    fn collect_member(&mut self, member: &ClassLikeMember<'_>, record: &mut TypeRecord) {
        match member {
            ClassLikeMember::TraitUse(trait_use) => record.traits.extend(
                trait_use
                    .trait_names
                    .iter()
                    .map(|name| self.names.class(name)),
            ),
            ClassLikeMember::Method(method) => {
                let name = local_name(&method.name);

                record.methods.push(name.clone());
                self.declare_member(
                    record,
                    DeclarationKind::Method,
                    name,
                    method.span(),
                    method.name.span(),
                );
            }
            ClassLikeMember::Constant(constant) => {
                for item in &constant.items {
                    let name = local_name(&item.name);

                    record.constants.push(name.clone());
                    self.declare_member(
                        record,
                        DeclarationKind::ClassConstant,
                        name,
                        item.span(),
                        item.name.span(),
                    );
                }
            }
            ClassLikeMember::EnumCase(case) => {
                let name = local_name(case.item.name());

                record.constants.push(name.clone());
                self.declare_member(
                    record,
                    DeclarationKind::EnumCase,
                    name,
                    case.span(),
                    case.item.name().span(),
                );
            }
            ClassLikeMember::Property(_) => {}
        }

        for property in PropertySyntax::all_in(member) {
            let name = property.name();

            record.properties.push(name.clone());
            self.declare_member(
                record,
                DeclarationKind::Property,
                name,
                property.span,
                property.variable.span,
            );
        }
    }

    fn declare_member(
        &mut self,
        declaring_type: &TypeRecord,
        kind: DeclarationKind,
        name: String,
        span: Span,
        name_span: Span,
    ) {
        self.declarations.push(DeclarationRecord {
            fqn: member_name(&declaring_type.fqn, &name),
            declaring_type: Some(declaring_type.fqn.clone()),
            ..self.declaration(kind, name, span, name_span)
        });
    }

    /// A declaration in the current namespace that belongs to no type.
    fn declaration(
        &self,
        kind: DeclarationKind,
        name: String,
        span: Span,
        name_span: Span,
    ) -> DeclarationRecord {
        DeclarationRecord {
            kind,
            fqn: self.names.declared(&name),
            name,
            namespace: self.names.namespace.clone(),
            declaring_type: None,
            span: self.source.map.span_record(span),
            name_span: self.source.map.span_record(name_span),
            file: None,
        }
    }

    fn push_node(&mut self, kind: CodeNodeKind, name: Option<String>, span: Span) {
        if !self.source.map.contains_source_span(span) {
            return;
        }

        self.nodes.push(CodeNodeRecord {
            kind,
            name,
            span: self.source.map.span_record(span),
            context: self.enclosing(),
            file: None,
        });
    }

    fn push_reference(
        &mut self,
        kind: ReferenceKind,
        name: String,
        span: Span,
        receiver: Option<Span>,
    ) {
        if !self.source.map.contains_source_span(span) {
            return;
        }

        self.references.push(ReferenceRecord {
            kind,
            name,
            receiver: receiver.and_then(|span| self.source.map.source_text(span)),
            span: self.source.map.span_record(span),
            context: self.enclosing(),
            file: None,
        });
    }
}

fn expression_identifier(expression: &Expression<'_>) -> Option<String> {
    match expression.unparenthesized() {
        Expression::Identifier(identifier) => Some(identifier_name(identifier)),
        _ => None,
    }
}

fn member_selector_name(selector: &ClassLikeMemberSelector<'_>) -> Option<String> {
    match selector {
        ClassLikeMemberSelector::Identifier(identifier) => Some(local_name(identifier)),
        _ => None,
    }
}

fn class_constant_selector_name(selector: &ClassLikeConstantSelector<'_>) -> Option<String> {
    match selector {
        ClassLikeConstantSelector::Identifier(identifier) => Some(local_name(identifier)),
        _ => None,
    }
}
