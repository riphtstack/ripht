//! Extracts PHP attribute records and [`SourceFactPolicy`](super::SourceFactPolicy)-configured facts.

use std::collections::{BTreeMap, BTreeSet};

use mago_span::{HasSpan, Span};
use mago_syntax::cst::{
    Access, Argument, Attribute, AttributeList, Call, ClassLikeMember, ClassLikeMemberSelector,
    Expression, Function, FunctionLikeParameter, Hint, Method, MethodBody, Modifier,
    ModifierSequenceExt, PartialApplication, Property, PropertyHookBody, PropertyHookConcreteBody,
    PropertyItem, Statement, Variable,
};
use mago_syntax_core::cst::Sequence;

use super::names::{Names, local_name, member_name};
use super::records::{
    SignatureParameterRecord, SourceFactKind, SourceFactRecord, TargetKind, Visibility,
    WriteVisibility,
};
use super::type_syntax::{PropertySyntax, TypeSyntax};
use super::{AnalysisSource, SourceFactPolicy};

pub(crate) struct FactCollector<'a> {
    pub(crate) source: &'a AnalysisSource,
    pub(crate) policy: &'a SourceFactPolicy,
    pub(crate) names: &'a Names,
    pub(crate) interface_tables: &'a BTreeMap<String, BTreeSet<String>>,
    pub(crate) facts: &'a mut Vec<SourceFactRecord>,
}

/// The declaration a fact is about.
#[derive(Clone, Copy)]
struct FactTarget<'a> {
    kind: TargetKind,
    name: &'a str,
    declaring_type: Option<&'a str>,
}

impl FactCollector<'_> {
    pub(crate) fn r#type(&mut self, syntax: &TypeSyntax<'_, '_>) {
        let target = FactTarget {
            kind: syntax.kind.fact_target(),
            name: &syntax.fqn,
            declaring_type: None,
        };
        let verbs = self.collect_declared_dispatchable_verbs(
            syntax.members,
            &self.dispatch_table_properties(syntax),
        );

        for attribute in attributes(syntax.attribute_lists) {
            let fact = self.attribute(attribute, target);

            self.facts.push(fact);
        }

        for member in syntax.members {
            if let ClassLikeMember::Method(method) = member {
                self.method(method, &syntax.fqn, &verbs);
            }

            for property in PropertySyntax::all_in(member) {
                self.property(&property, &syntax.fqn);
            }
        }
    }

    pub(crate) fn function(&mut self, function: &Function<'_>, fqn: &str) {
        let target = FactTarget {
            kind: TargetKind::Function,
            name: fqn,
            declaring_type: None,
        };

        for attribute in attributes(function.attribute_lists.as_slice()) {
            let fact = self.attribute(attribute, target);

            self.facts.push(fact);
        }

        for parameter in &function.parameter_list.parameters {
            self.parameter(parameter, target);
        }
    }

    fn method(&mut self, method: &Method<'_>, declaring_type: &str, verbs: &BTreeSet<String>) {
        let name = local_name(&method.name);
        let target_name = member_name(declaring_type, &name);
        let target = FactTarget {
            kind: TargetKind::Method,
            name: &target_name,
            declaring_type: Some(declaring_type),
        };

        for attribute in attributes(method.attribute_lists.as_slice()) {
            let fact = self.attribute(attribute, target);

            self.facts.push(fact);
        }

        let signature = if self.policy.is_executable_method(&name) {
            Some(SourceFactKind::ExecutableSignature)
        } else if verbs.contains(&name) {
            Some(SourceFactKind::DispatchableVerbSignature)
        } else {
            None
        };

        if let Some(kind) = signature {
            let fact = SourceFactRecord {
                return_type: method
                    .return_type_hint
                    .as_ref()
                    .and_then(|hint| self.source.map.source_text(hint.hint.span())),
                parameters: signature_parameters(self.source, method),
                ..self.fact(kind, name, method.name.span(), target)
            };

            self.facts.push(fact);
        }

        for parameter in &method.parameter_list.parameters {
            self.parameter(parameter, target);
        }
    }

    fn parameter(&mut self, parameter: &FunctionLikeParameter<'_>, function: FactTarget<'_>) {
        let target = FactTarget {
            kind: TargetKind::Parameter,
            ..function
        };

        for attribute in attributes(parameter.attribute_lists.as_slice()) {
            let fact = SourceFactRecord {
                parameter: Some(String::from_utf8_lossy(parameter.variable.name).into_owned()),
                type_hint: self.hint_text(parameter.hint.as_ref()),
                ..self.attribute(attribute, target)
            };
            let validates = self.policy.is_validation_attribute(&fact.name);

            self.facts.push(fact.clone());

            if validates {
                self.facts.push(SourceFactRecord {
                    kind: SourceFactKind::ValidateParameter,
                    ..fact
                });
            }
        }
    }

    fn property(&mut self, property: &PropertySyntax<'_, '_>, declaring_type: &str) {
        let name = property.name();
        let target_name = member_name(declaring_type, &name);
        let target = FactTarget {
            kind: TargetKind::Property,
            name: &target_name,
            declaring_type: Some(declaring_type),
        };

        for attribute in attributes(property.attribute_lists) {
            let fact = self.attribute(attribute, target);
            let injects = self.policy.is_injection_attribute(&fact.name);

            self.facts.push(fact.clone());

            if injects {
                let fact = SourceFactRecord {
                    kind: SourceFactKind::InjectProperty,
                    property: Some(name.clone()),
                    type_hint: self.hint_text(property.hint),
                    visibility: visibility(property.modifiers),
                    read_visibility: read_visibility(property.modifiers),
                    write_visibility: write_visibility(property.modifiers),
                    is_static: Some(property.modifiers.contains_static()),
                    is_readonly: Some(property.modifiers.contains_readonly()),
                    property_shape: Some(property.shape),
                    ..fact
                };

                self.facts.push(fact);
            }
        }
    }

    fn attribute(&self, attribute: &Attribute<'_>, target: FactTarget<'_>) -> SourceFactRecord {
        self.fact(
            SourceFactKind::Attribute,
            self.names.class(&attribute.name),
            attribute.span(),
            target,
        )
    }

    /// A fact with only the fields every kind of fact has.
    fn fact(
        &self,
        kind: SourceFactKind,
        name: String,
        span: Span,
        target: FactTarget<'_>,
    ) -> SourceFactRecord {
        SourceFactRecord {
            kind,
            name,
            span: self.source.map.span_record(span),
            target_kind: target.kind,
            target_name: target.name.to_string(),
            declaring_type: target.declaring_type.map(ToString::to_string),
            parameter: None,
            property: None,
            type_hint: None,
            return_type: None,
            parameters: Vec::new(),
            visibility: None,
            read_visibility: None,
            write_visibility: None,
            is_static: None,
            is_readonly: None,
            property_shape: None,
            file: None,
        }
    }

    fn hint_text(&self, hint: Option<&Hint<'_>>) -> Option<String> {
        hint.and_then(|hint| self.source.map.source_text(hint.span()))
    }

    fn dispatch_table_properties(&self, syntax: &TypeSyntax<'_, '_>) -> BTreeSet<String> {
        let mut tables = BTreeSet::new();

        for interface in syntax.interfaces() {
            let interface = self.names.class(interface);

            tables.extend(
                self.policy
                    .dispatch_table_properties(&interface)
                    .map(ToString::to_string),
            );
            tables.extend(
                self.interface_tables
                    .get(&interface)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }

        tables
    }

    fn collect_declared_dispatchable_verbs(
        &self,
        members: &[ClassLikeMember<'_>],
        table_properties: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let methods = members
            .iter()
            .filter_map(|member| match member {
                ClassLikeMember::Method(method) => Some((local_name(&method.name), method)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        let mut verbs = BTreeSet::new();

        if table_properties.is_empty() {
            return verbs;
        }

        for member in members {
            if let ClassLikeMember::Property(Property::Hooked(property)) = member {
                if !property_item_matches_table(&property.item, table_properties) {
                    continue;
                }

                for hook in &property.hook_list.hooks {
                    self.collect_dispatchable_verbs_from_hook_body(
                        &hook.body, &methods, &mut verbs,
                    );
                }
            }
        }

        self.collect_dispatchable_verbs_from_constructor_assignments(
            &methods,
            table_properties,
            &mut verbs,
        );

        verbs
    }

    fn collect_dispatchable_verbs_from_constructor_assignments<'ast>(
        &self,
        methods: &BTreeMap<String, &Method<'ast>>,
        table_properties: &BTreeSet<String>,
        verbs: &mut BTreeSet<String>,
    ) {
        let Some(assignment_method) = self.policy.table_assignment_method_name() else {
            return;
        };
        let Some(method) = methods.get(assignment_method) else {
            return;
        };
        let MethodBody::Concrete(block) = &method.body else {
            return;
        };

        for statement in &block.statements {
            let Statement::Expression(statement) = statement else {
                continue;
            };
            let Expression::Assignment(assignment) = statement.expression else {
                continue;
            };

            if !assignment.operator.is_assign()
                || !this_property_name(assignment.lhs)
                    .is_some_and(|property| table_properties.contains(&property))
            {
                continue;
            }

            self.collect_dispatchable_verbs_from_table_expression(assignment.rhs, methods, verbs);
        }
    }

    fn collect_dispatchable_verbs_from_hook_body<'ast>(
        &self,
        body: &PropertyHookBody<'ast>,
        methods: &BTreeMap<String, &Method<'ast>>,
        verbs: &mut BTreeSet<String>,
    ) {
        let PropertyHookBody::Concrete(body) = body else {
            return;
        };

        match body {
            PropertyHookConcreteBody::Expression(body) => {
                self.collect_dispatchable_verbs_from_table_expression(
                    body.expression,
                    methods,
                    verbs,
                );
            }
            PropertyHookConcreteBody::Block(block) => {
                for statement in &block.statements {
                    if let Statement::Return(statement) = statement
                        && let Some(expression) = statement.value
                    {
                        self.collect_dispatchable_verbs_from_table_expression(
                            expression, methods, verbs,
                        );
                    }
                }
            }
        }
    }

    fn collect_dispatchable_verbs_from_table_expression<'ast>(
        &self,
        expression: &Expression<'ast>,
        methods: &BTreeMap<String, &Method<'ast>>,
        verbs: &mut BTreeSet<String>,
    ) {
        if let Some(method_name) = this_method_call_name(expression) {
            self.collect_dispatchable_verbs_from_helper_method(&method_name, methods, verbs);

            return;
        }

        self.collect_dispatchable_verbs_from_table_call(expression, methods, verbs);
    }

    fn collect_dispatchable_verbs_from_helper_method<'ast>(
        &self,
        method_name: &str,
        methods: &BTreeMap<String, &Method<'ast>>,
        verbs: &mut BTreeSet<String>,
    ) {
        let Some(method) = methods.get(method_name) else {
            return;
        };
        let MethodBody::Concrete(block) = &method.body else {
            return;
        };

        for statement in &block.statements {
            if let Statement::Return(statement) = statement
                && let Some(expression) = statement.value
            {
                self.collect_dispatchable_verbs_from_table_call(expression, methods, verbs);
            }
        }
    }

    fn collect_dispatchable_verbs_from_table_call<'ast>(
        &self,
        expression: &Expression<'ast>,
        methods: &BTreeMap<String, &Method<'ast>>,
        verbs: &mut BTreeSet<String>,
    ) {
        let Expression::Call(Call::StaticMethod(call)) = expression else {
            return;
        };

        if !self.is_table_from_call(call.class, &call.method) {
            return;
        }

        for argument in &call.argument_list.arguments {
            collect_dispatchable_verbs_from_table_argument(argument, methods, verbs);
        }
    }

    fn is_table_from_call(
        &self,
        class: &Expression<'_>,
        method: &ClassLikeMemberSelector<'_>,
    ) -> bool {
        let Expression::Identifier(class) = class else {
            return false;
        };
        let Some(method) = member_selector_name(method) else {
            return false;
        };

        self.policy
            .is_table_factory(&self.names.class(class), &method)
    }
}

/// The properties that hold a dispatch table, for each interface in `statements` that extends a
/// dispatchable one.
pub(crate) fn interface_tables(
    names: &Names,
    statements: &[Statement<'_>],
    policy: &SourceFactPolicy,
) -> BTreeMap<String, BTreeSet<String>> {
    statements
        .iter()
        .filter_map(|statement| match statement {
            Statement::Interface(interface) => Some(TypeSyntax::interface(interface, names)),
            _ => None,
        })
        .filter(|syntax| {
            syntax
                .parents()
                .any(|parent| policy.is_dispatchable_interface(&names.class(parent)))
        })
        .map(|syntax| {
            let properties = syntax
                .members
                .iter()
                .flat_map(PropertySyntax::all_in)
                .map(|property| property.name().trim_start_matches('$').to_string())
                .collect();

            (syntax.fqn, properties)
        })
        .collect()
}

fn attributes<'ast, 'arena>(
    attribute_lists: &'ast [AttributeList<'arena>],
) -> impl Iterator<Item = &'ast Attribute<'arena>> {
    attribute_lists
        .iter()
        .flat_map(|list| list.attributes.iter())
}

fn collect_dispatchable_verbs_from_table_argument<'ast>(
    argument: &Argument<'ast>,
    methods: &BTreeMap<String, &Method<'ast>>,
    verbs: &mut BTreeSet<String>,
) {
    collect_dispatchable_verbs_from_array(argument.value(), methods, verbs);
}

fn collect_dispatchable_verbs_from_array<'ast>(
    expression: &Expression<'ast>,
    methods: &BTreeMap<String, &Method<'ast>>,
    verbs: &mut BTreeSet<String>,
) {
    let Expression::Array(array) = expression else {
        return;
    };

    for element in &array.elements {
        if let Some(expression) = element.get_value() {
            collect_dispatchable_verb_from_table_value(expression, methods, verbs);
        }
    }
}

fn collect_dispatchable_verb_from_table_value<'ast>(
    expression: &Expression<'ast>,
    methods: &BTreeMap<String, &Method<'ast>>,
    verbs: &mut BTreeSet<String>,
) {
    if let Some(method_name) = this_partial_method_name(expression)
        && methods.contains_key(&method_name)
    {
        verbs.insert(method_name);
    }

    match expression {
        Expression::Array(array) => {
            for element in &array.elements {
                if let Some(expression) = element.get_value() {
                    collect_dispatchable_verb_from_table_value(expression, methods, verbs);
                }
            }
        }
        Expression::Call(Call::Method(call)) => {
            collect_dispatchable_verb_from_table_value(call.object, methods, verbs);

            for argument in &call.argument_list.arguments {
                collect_dispatchable_verb_from_table_value(argument.value(), methods, verbs);
            }
        }
        Expression::Call(Call::StaticMethod(call)) => {
            for argument in &call.argument_list.arguments {
                collect_dispatchable_verb_from_table_value(argument.value(), methods, verbs);
            }
        }
        _ => {}
    }
}

fn this_method_call_name(expression: &Expression<'_>) -> Option<String> {
    let Expression::Call(Call::Method(call)) = expression else {
        return None;
    };

    if !is_this_expression(call.object) {
        return None;
    }

    member_selector_name(&call.method)
}

fn this_partial_method_name(expression: &Expression<'_>) -> Option<String> {
    let Expression::PartialApplication(PartialApplication::Method(method)) = expression else {
        return None;
    };

    if !method.argument_list.is_first_class_callable() || !is_this_expression(method.object) {
        return None;
    }

    member_selector_name(&method.method)
}

fn member_selector_name(selector: &ClassLikeMemberSelector<'_>) -> Option<String> {
    match selector {
        ClassLikeMemberSelector::Identifier(identifier) => Some(local_name(identifier)),
        _ => None,
    }
}

fn is_this_expression(expression: &Expression<'_>) -> bool {
    matches!(
        expression,
        Expression::Variable(Variable::Direct(variable)) if variable.name == b"$this"
    )
}

fn property_item_matches_table(
    item: &PropertyItem<'_>,
    table_properties: &BTreeSet<String>,
) -> bool {
    table_properties.contains(&property_item_name(item))
}

fn property_item_name(item: &PropertyItem<'_>) -> String {
    String::from_utf8_lossy(item.variable().name)
        .trim_start_matches('$')
        .to_string()
}

fn this_property_name(expression: &Expression<'_>) -> Option<String> {
    let Expression::Access(Access::Property(property)) = expression else {
        return None;
    };

    if !is_this_expression(property.object) {
        return None;
    }

    member_selector_name(&property.property)
}

fn signature_parameters(
    source: &AnalysisSource,
    method: &Method<'_>,
) -> Vec<SignatureParameterRecord> {
    method
        .parameter_list
        .parameters
        .iter()
        .map(|parameter| SignatureParameterRecord {
            name: String::from_utf8_lossy(parameter.variable.name).into_owned(),
            span: source.map.span_record(parameter.span()),
            type_hint: parameter
                .hint
                .as_ref()
                .and_then(|hint| source.map.source_text(hint.span())),
            variadic: parameter.is_variadic(),
            by_reference: parameter.is_reference(),
            has_default: parameter.default_value.is_some(),
        })
        .collect()
}

fn visibility(modifiers: &Sequence<'_, Modifier<'_>>) -> Option<Visibility> {
    modifiers
        .get_first_read_visibility()
        .and_then(visibility_of)
}

fn read_visibility(modifiers: &Sequence<'_, Modifier<'_>>) -> Option<Visibility> {
    modifiers
        .get_first_read_visibility()
        .and_then(visibility_of)
        .or_else(|| {
            modifiers
                .get_first_write_visibility()
                .map(|_| Visibility::Public)
        })
}

fn write_visibility(modifiers: &Sequence<'_, Modifier<'_>>) -> Option<WriteVisibility> {
    modifiers
        .get_first_write_visibility()
        .and_then(|modifier| match modifier {
            Modifier::PublicSet(_) => Some(WriteVisibility::PublicSet),
            Modifier::ProtectedSet(_) => Some(WriteVisibility::ProtectedSet),
            Modifier::PrivateSet(_) => Some(WriteVisibility::PrivateSet),
            _ => None,
        })
}

fn visibility_of(modifier: &Modifier<'_>) -> Option<Visibility> {
    match modifier {
        Modifier::Public(_) => Some(Visibility::Public),
        Modifier::Protected(_) => Some(Visibility::Protected),
        Modifier::Private(_) => Some(Visibility::Private),
        _ => None,
    }
}
