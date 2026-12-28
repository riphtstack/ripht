//! Extracts PHP attribute records and [`SourceFactPolicy`](super::SourceFactPolicy)-configured facts.

use std::collections::{BTreeMap, BTreeSet};

use mago_span::{HasSpan, Span};
use mago_syntax::cst::{
    Access, Argument, Attribute, AttributeList, Call, ClassLikeMember, ClassLikeMemberSelector,
    Expression, FunctionLikeParameter, Hint, Implements, Method, MethodBody, Modifier,
    ModifierSequenceExt, Namespace, PartialApplication, Program, Property, PropertyHookBody,
    PropertyHookConcreteBody, PropertyItem, Statement, Variable,
};
use mago_syntax_core::cst::Sequence;

use super::records::{
    PropertyShape, SignatureParameterRecord, SourceFactKind, SourceFactRecord, TargetKind,
    Visibility, WriteVisibility,
};
use super::{
    AnalysisSource, SourceFactPolicy, identifier_name, local_name, member_name, qualified_name,
};

struct FactContext<'a> {
    namespace: Option<String>,
    declaring_type: Option<String>,
    dispatchable_verbs: BTreeSet<String>,
    policy: &'a SourceFactPolicy,
}

struct ParameterFactTarget<'a> {
    target_kind: TargetKind,
    target_name: &'a str,
    declaring_type: Option<&'a str>,
    parameter_name: &'a str,
    hint: Option<&'a Hint<'a>>,
}

struct PropertyFactTarget<'a, 'ast> {
    declaring_type: &'a str,
    attribute_lists: &'a [AttributeList<'ast>],
    modifiers: &'a Sequence<'ast, Modifier<'ast>>,
    hint: Option<&'a Hint<'ast>>,
    property_shape: PropertyShape,
    policy: &'a SourceFactPolicy,
}

pub(crate) fn collect_source_facts(
    source: &AnalysisSource,
    program: &Program<'_>,
    policy: &SourceFactPolicy,
) -> Vec<SourceFactRecord> {
    let mut facts = Vec::new();
    collect_statement_facts(
        source,
        &FactContext {
            namespace: None,
            declaring_type: None,
            dispatchable_verbs: BTreeSet::new(),
            policy,
        },
        program.statements.as_slice(),
        &mut facts,
    );
    facts
}

fn collect_statement_facts(
    source: &AnalysisSource,
    context: &FactContext<'_>,
    statements: &[Statement<'_>],
    facts: &mut Vec<SourceFactRecord>,
) {
    let boundary_interfaces =
        boundary_interface_tables(context.namespace.as_deref(), statements, context.policy);

    for statement in statements {
        match statement {
            Statement::Namespace(namespace) => {
                collect_namespace_facts(source, context, namespace, facts);
            }
            Statement::Class(class) => {
                let name = local_name(&class.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);
                let dispatchable_tables = dispatchable_table_properties(
                    class.implements.as_ref(),
                    &boundary_interfaces,
                    context.policy,
                );
                let dispatchable_verbs = collect_declared_dispatchable_verbs(
                    class.members.as_slice(),
                    &dispatchable_tables,
                    context.policy,
                );

                collect_attribute_facts(
                    source,
                    class.attribute_lists.as_slice(),
                    TargetKind::Class,
                    &fqn,
                    None,
                    facts,
                );
                collect_member_facts(
                    source,
                    &context.for_type(fqn, dispatchable_verbs),
                    class.members.as_slice(),
                    facts,
                );
            }
            Statement::Interface(interface) => {
                let name = local_name(&interface.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);

                collect_attribute_facts(
                    source,
                    interface.attribute_lists.as_slice(),
                    TargetKind::Interface,
                    &fqn,
                    None,
                    facts,
                );
                collect_member_facts(
                    source,
                    &context.for_type(fqn, BTreeSet::new()),
                    interface.members.as_slice(),
                    facts,
                );
            }
            Statement::Trait(r#trait) => {
                let name = local_name(&r#trait.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);

                collect_attribute_facts(
                    source,
                    r#trait.attribute_lists.as_slice(),
                    TargetKind::Trait,
                    &fqn,
                    None,
                    facts,
                );
                collect_member_facts(
                    source,
                    &context.for_type(fqn, BTreeSet::new()),
                    r#trait.members.as_slice(),
                    facts,
                );
            }
            Statement::Enum(r#enum) => {
                let name = local_name(&r#enum.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);

                collect_attribute_facts(
                    source,
                    r#enum.attribute_lists.as_slice(),
                    TargetKind::Enum,
                    &fqn,
                    None,
                    facts,
                );
                collect_member_facts(
                    source,
                    &context.for_type(fqn, BTreeSet::new()),
                    r#enum.members.as_slice(),
                    facts,
                );
            }
            Statement::Function(function) => {
                let name = local_name(&function.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);

                collect_attribute_facts(
                    source,
                    function.attribute_lists.as_slice(),
                    TargetKind::Function,
                    &fqn,
                    None,
                    facts,
                );

                for parameter in &function.parameter_list.parameters {
                    collect_parameter_facts(source, None, &fqn, parameter, context.policy, facts);
                }
            }
            _ => {}
        }
    }
}

fn collect_namespace_facts(
    source: &AnalysisSource,
    parent: &FactContext<'_>,
    namespace: &Namespace<'_>,
    facts: &mut Vec<SourceFactRecord>,
) {
    let context = FactContext {
        namespace: namespace.name.as_ref().map(identifier_name),
        declaring_type: None,
        dispatchable_verbs: BTreeSet::new(),
        policy: parent.policy,
    };

    collect_statement_facts(source, &context, namespace.statements().as_slice(), facts);
}

fn collect_member_facts(
    source: &AnalysisSource,
    context: &FactContext<'_>,
    members: &[ClassLikeMember<'_>],
    facts: &mut Vec<SourceFactRecord>,
) {
    for member in members {
        match member {
            ClassLikeMember::Method(method) => collect_method_facts(source, context, method, facts),
            ClassLikeMember::Property(property) => {
                collect_property_facts(source, context, property, facts)
            }
            _ => {}
        }
    }
}

fn collect_method_facts(
    source: &AnalysisSource,
    context: &FactContext<'_>,
    method: &Method<'_>,
    facts: &mut Vec<SourceFactRecord>,
) {
    let Some(declaring_type) = context.declaring_type.as_deref() else {
        return;
    };

    let name = local_name(&method.name);
    let target_name = member_name(declaring_type, &name);

    collect_attribute_facts(
        source,
        method.attribute_lists.as_slice(),
        TargetKind::Method,
        &target_name,
        Some(declaring_type),
        facts,
    );

    if context.policy.is_executable_method(&name) {
        facts.push(source_fact(
            source,
            SourceFactKind::ExecutableSignature,
            &name,
            method.name.span(),
            TargetKind::Method,
            &target_name,
            Some(declaring_type),
            None,
            None,
            None,
            method
                .return_type_hint
                .as_ref()
                .and_then(|hint| source.map.source_text(hint.hint.span())),
            signature_parameters(source, method),
            None,
            None,
            None,
            None,
            None,
            None,
        ));
    } else if context.dispatchable_verbs.contains(&name) {
        facts.push(source_fact(
            source,
            SourceFactKind::DispatchableVerbSignature,
            &name,
            method.name.span(),
            TargetKind::Method,
            &target_name,
            Some(declaring_type),
            None,
            None,
            None,
            method
                .return_type_hint
                .as_ref()
                .and_then(|hint| source.map.source_text(hint.hint.span())),
            signature_parameters(source, method),
            None,
            None,
            None,
            None,
            None,
            None,
        ));
    }

    for parameter in &method.parameter_list.parameters {
        collect_parameter_facts(
            source,
            Some(declaring_type),
            &target_name,
            parameter,
            context.policy,
            facts,
        );
    }
}

fn collect_declared_dispatchable_verbs(
    members: &[ClassLikeMember<'_>],
    table_properties: &BTreeSet<String>,
    policy: &SourceFactPolicy,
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
                collect_dispatchable_verbs_from_hook_body(&hook.body, &methods, policy, &mut verbs);
            }
        }
    }

    collect_dispatchable_verbs_from_constructor_assignments(
        &methods,
        table_properties,
        policy,
        &mut verbs,
    );

    verbs
}

fn collect_dispatchable_verbs_from_constructor_assignments<'ast>(
    methods: &BTreeMap<String, &Method<'ast>>,
    table_properties: &BTreeSet<String>,
    policy: &SourceFactPolicy,
    verbs: &mut BTreeSet<String>,
) {
    let Some(assignment_method) = policy.table_assignment_method_name() else {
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

        collect_dispatchable_verbs_from_table_expression(assignment.rhs, methods, policy, verbs);
    }
}

fn collect_dispatchable_verbs_from_hook_body<'ast>(
    body: &PropertyHookBody<'ast>,
    methods: &BTreeMap<String, &Method<'ast>>,
    policy: &SourceFactPolicy,
    verbs: &mut BTreeSet<String>,
) {
    let PropertyHookBody::Concrete(body) = body else {
        return;
    };

    match body {
        PropertyHookConcreteBody::Expression(body) => {
            collect_dispatchable_verbs_from_table_expression(
                body.expression,
                methods,
                policy,
                verbs,
            );
        }
        PropertyHookConcreteBody::Block(block) => {
            for statement in &block.statements {
                if let Statement::Return(statement) = statement
                    && let Some(expression) = statement.value
                {
                    collect_dispatchable_verbs_from_table_expression(
                        expression, methods, policy, verbs,
                    );
                }
            }
        }
    }
}

fn collect_dispatchable_verbs_from_table_expression<'ast>(
    expression: &Expression<'ast>,
    methods: &BTreeMap<String, &Method<'ast>>,
    policy: &SourceFactPolicy,
    verbs: &mut BTreeSet<String>,
) {
    if let Some(method_name) = this_method_call_name(expression) {
        collect_dispatchable_verbs_from_helper_method(&method_name, methods, policy, verbs);

        return;
    }

    collect_dispatchable_verbs_from_table_call(expression, methods, policy, verbs);
}

fn collect_dispatchable_verbs_from_helper_method<'ast>(
    method_name: &str,
    methods: &BTreeMap<String, &Method<'ast>>,
    policy: &SourceFactPolicy,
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
            collect_dispatchable_verbs_from_table_call(expression, methods, policy, verbs);
        }
    }
}

fn collect_dispatchable_verbs_from_table_call<'ast>(
    expression: &Expression<'ast>,
    methods: &BTreeMap<String, &Method<'ast>>,
    policy: &SourceFactPolicy,
    verbs: &mut BTreeSet<String>,
) {
    let Expression::Call(Call::StaticMethod(call)) = expression else {
        return;
    };

    if !is_table_from_call(call.class, &call.method, policy) {
        return;
    }

    for argument in &call.argument_list.arguments {
        collect_dispatchable_verbs_from_table_argument(argument, methods, verbs);
    }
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

fn is_table_from_call(
    class: &Expression<'_>,
    method: &ClassLikeMemberSelector<'_>,
    policy: &SourceFactPolicy,
) -> bool {
    let Expression::Identifier(class) = class else {
        return false;
    };
    let Some(method) = member_selector_name(method) else {
        return false;
    };

    policy.is_table_factory(&identifier_name(class), &method)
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

fn collect_parameter_facts(
    source: &AnalysisSource,
    declaring_type: Option<&str>,
    target_name: &str,
    parameter: &FunctionLikeParameter<'_>,
    policy: &SourceFactPolicy,
    facts: &mut Vec<SourceFactRecord>,
) {
    let parameter_name = String::from_utf8_lossy(parameter.variable.name).into_owned();

    collect_attribute_facts_for_parameter(
        source,
        parameter.attribute_lists.as_slice(),
        &ParameterFactTarget {
            target_kind: TargetKind::Parameter,
            target_name,
            declaring_type,
            parameter_name: &parameter_name,
            hint: parameter.hint.as_ref(),
        },
        policy,
        facts,
    );
}

fn collect_property_facts(
    source: &AnalysisSource,
    context: &FactContext<'_>,
    property: &Property<'_>,
    facts: &mut Vec<SourceFactRecord>,
) {
    let Some(declaring_type) = context.declaring_type.as_deref() else {
        return;
    };

    match property {
        Property::Plain(plain) => {
            for item in &plain.items {
                collect_property_item_facts(
                    source,
                    &PropertyFactTarget {
                        declaring_type,
                        attribute_lists: plain.attribute_lists.as_slice(),
                        modifiers: &plain.modifiers,
                        hint: plain.hint.as_ref(),
                        property_shape: PropertyShape::Plain,
                        policy: context.policy,
                    },
                    item,
                    facts,
                );
            }
        }
        Property::Hooked(hooked) => {
            collect_property_item_facts(
                source,
                &PropertyFactTarget {
                    declaring_type,
                    attribute_lists: hooked.attribute_lists.as_slice(),
                    modifiers: &hooked.modifiers,
                    hint: hooked.hint.as_ref(),
                    property_shape: PropertyShape::Hooked,
                    policy: context.policy,
                },
                &hooked.item,
                facts,
            );
        }
    }
}

fn collect_property_item_facts<'ast>(
    source: &AnalysisSource,
    target: &PropertyFactTarget<'_, 'ast>,
    item: &PropertyItem<'_>,
    facts: &mut Vec<SourceFactRecord>,
) {
    let variable = match item {
        PropertyItem::Abstract(item) => &item.variable,
        PropertyItem::Concrete(item) => &item.variable,
    };

    let property_name = String::from_utf8_lossy(variable.name).into_owned();
    let target_name = member_name(target.declaring_type, &property_name);

    collect_attribute_facts(
        source,
        target.attribute_lists,
        TargetKind::Property,
        &target_name,
        Some(target.declaring_type),
        facts,
    );

    for attribute in target
        .attribute_lists
        .iter()
        .flat_map(|list| list.attributes.iter())
    {
        if !target_policy_injects(target, attribute) {
            continue;
        }

        facts.push(source_fact(
            source,
            SourceFactKind::InjectProperty,
            &attribute_name(attribute),
            attribute.span(),
            TargetKind::Property,
            &target_name,
            Some(target.declaring_type),
            None,
            Some(property_name.clone()),
            target
                .hint
                .and_then(|hint| source.map.source_text(hint.span())),
            None,
            Vec::new(),
            visibility(target.modifiers),
            read_visibility(target.modifiers),
            write_visibility(target.modifiers),
            Some(target.modifiers.contains_static()),
            Some(target.modifiers.contains_readonly()),
            Some(target.property_shape),
        ));
    }
}

fn collect_attribute_facts_for_parameter(
    source: &AnalysisSource,
    attribute_lists: &[AttributeList<'_>],
    target: &ParameterFactTarget<'_>,
    policy: &SourceFactPolicy,
    facts: &mut Vec<SourceFactRecord>,
) {
    for attribute in attribute_lists
        .iter()
        .flat_map(|list| list.attributes.iter())
    {
        collect_attribute_fact_for_parameter(source, attribute, target, policy, facts);
    }
}

fn collect_attribute_fact_for_parameter(
    source: &AnalysisSource,
    attribute: &Attribute<'_>,
    target: &ParameterFactTarget<'_>,
    policy: &SourceFactPolicy,
    facts: &mut Vec<SourceFactRecord>,
) {
    let name = attribute_name(attribute);

    facts.push(source_fact(
        source,
        SourceFactKind::Attribute,
        &name,
        attribute.span(),
        target.target_kind,
        target.target_name,
        target.declaring_type,
        Some(target.parameter_name.to_string()),
        None,
        target
            .hint
            .and_then(|hint| source.map.source_text(hint.span())),
        None,
        Vec::new(),
        None,
        None,
        None,
        None,
        None,
        None,
    ));

    if policy.is_validation_attribute(&name) {
        facts.push(source_fact(
            source,
            SourceFactKind::ValidateParameter,
            &name,
            attribute.span(),
            target.target_kind,
            target.target_name,
            target.declaring_type,
            Some(target.parameter_name.to_string()),
            None,
            target
                .hint
                .and_then(|hint| source.map.source_text(hint.span())),
            None,
            Vec::new(),
            None,
            None,
            None,
            None,
            None,
            None,
        ));
    }
}

fn collect_attribute_facts(
    source: &AnalysisSource,
    attribute_lists: &[AttributeList<'_>],
    target_kind: TargetKind,
    target_name: &str,
    declaring_type: Option<&str>,
    facts: &mut Vec<SourceFactRecord>,
) {
    for attribute in attribute_lists
        .iter()
        .flat_map(|list| list.attributes.iter())
    {
        let name = attribute_name(attribute);

        facts.push(source_fact(
            source,
            SourceFactKind::Attribute,
            &name,
            attribute.span(),
            target_kind,
            target_name,
            declaring_type,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            None,
            None,
            None,
            None,
            None,
        ));
    }
}

fn attribute_name(attribute: &Attribute<'_>) -> String {
    identifier_name(&attribute.name)
}

fn target_policy_injects(target: &PropertyFactTarget<'_, '_>, attribute: &Attribute<'_>) -> bool {
    target
        .policy
        .is_injection_attribute(&attribute_name(attribute))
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

fn boundary_interface_tables(
    namespace: Option<&str>,
    statements: &[Statement<'_>],
    policy: &SourceFactPolicy,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut tables = BTreeMap::new();

    for statement in statements {
        let Statement::Interface(interface) = statement else {
            continue;
        };
        if !interface.extends.as_ref().is_some_and(|extends| {
            extends
                .types
                .iter()
                .map(identifier_name)
                .any(|name| policy.is_dispatchable_interface(&name))
        }) {
            continue;
        }

        let mut properties = BTreeSet::new();
        for member in &interface.members {
            if let ClassLikeMember::Property(property) = member {
                collect_property_names(property, &mut properties);
            }
        }

        if properties.is_empty() {
            continue;
        }

        let name = local_name(&interface.name);
        let fqn = qualified_name(namespace, &name);
        tables.insert(name, properties.clone());
        tables.insert(fqn, properties);
    }

    tables
}

fn dispatchable_table_properties(
    implements: Option<&Implements<'_>>,
    boundary_interfaces: &BTreeMap<String, BTreeSet<String>>,
    policy: &SourceFactPolicy,
) -> BTreeSet<String> {
    let mut tables = BTreeSet::new();
    let Some(implements) = implements else {
        return tables;
    };

    for implemented in implements.types.iter().map(identifier_name) {
        if let Some(property) = policy.dispatch_table_property(&implemented) {
            tables.insert(property.to_string());
        }

        if let Some(properties) = boundary_interfaces.get(&implemented) {
            tables.extend(properties.iter().cloned());
        }

        if let Some(properties) =
            boundary_interfaces.get(implemented.rsplit('\\').next().unwrap_or(&implemented))
        {
            tables.extend(properties.iter().cloned());
        }
    }

    tables
}

fn collect_property_names(property: &Property<'_>, properties: &mut BTreeSet<String>) {
    match property {
        Property::Plain(plain) => {
            for item in &plain.items {
                properties.insert(property_item_name(item));
            }
        }
        Property::Hooked(hooked) => {
            properties.insert(property_item_name(&hooked.item));
        }
    }
}

fn visibility(modifiers: &Sequence<'_, Modifier<'_>>) -> Option<Visibility> {
    modifiers.get_first_visibility().and_then(visibility_of)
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

#[allow(clippy::too_many_arguments)]
fn source_fact(
    source: &AnalysisSource,
    kind: SourceFactKind,
    name: &str,
    span: Span,
    target_kind: TargetKind,
    target_name: &str,
    declaring_type: Option<&str>,
    parameter: Option<String>,
    property: Option<String>,
    type_hint: Option<String>,
    return_type: Option<String>,
    parameters: Vec<SignatureParameterRecord>,
    visibility: Option<Visibility>,
    read_visibility: Option<Visibility>,
    write_visibility: Option<WriteVisibility>,
    is_static: Option<bool>,
    is_readonly: Option<bool>,
    property_shape: Option<PropertyShape>,
) -> SourceFactRecord {
    SourceFactRecord {
        kind,
        name: name.to_string(),
        span: source.map.span_record(span),
        target_kind,
        target_name: target_name.to_string(),
        declaring_type: declaring_type.map(ToString::to_string),
        parameter,
        property,
        type_hint,
        return_type,
        parameters,
        visibility,
        read_visibility,
        write_visibility,
        is_static,
        is_readonly,
        property_shape,
        file: None,
    }
}

impl<'a> FactContext<'a> {
    fn for_type(&self, declaring_type: String, dispatchable_verbs: BTreeSet<String>) -> Self {
        Self {
            namespace: self.namespace.clone(),
            declaring_type: Some(declaring_type),
            dispatchable_verbs,
            policy: self.policy,
        }
    }
}
