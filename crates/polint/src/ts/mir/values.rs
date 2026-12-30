//! What the data-flow program needs from a file beside its MIR rows: how each
//! body takes its parameters, what a class runs, and which calls and functions
//! are written, to find those the lowering never reached.

use std::collections::{BTreeMap, BTreeSet};

use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentExpression, AssignmentTarget, CallExpression, Class,
    ClassElement, ExportDefaultDeclaration, ExportDefaultDeclarationKind, Expression,
    FormalParameters, Function, IdentifierReference, ImportExpression, JSXAttribute,
    JSXAttributeItem, JSXAttributeName, JSXChild, JSXElement, JSXElementName, JSXOpeningElement,
    JSXOpeningFragment, JSXSpreadAttribute, MethodDefinitionKind, NewExpression, ObjectProperty,
    Program, PropertyKey, PropertyKind, ReturnStatement, Statement, StaticMemberExpression, TSType,
    TSTypeName, TaggedTemplateExpression, UpdateExpression, VariableDeclaration,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::ScopeFlags;
use oxc_span::{GetSpan, Span};

use super::lower::{call_site_for_span, property_init_function_span};
use super::plain::plain_receivers;
use crate::analysis_neutral::ids::{CallSiteId, MirBodyId};
use crate::analysis_neutral::mir_body::MirOutput;
use crate::ts::object_method_function_span;
use crate::ts::spans::{
    normalized_call_expression_span, normalized_new_expression_span,
    normalized_tagged_template_span,
};

/// The projection of a value whose elements or properties are spread.
pub(crate) const SPREAD: &str = "spread element";
/// The projection of a call argument that is spread.
pub(crate) const SPREAD_ARGUMENT: &str = "spread argument";
/// The projection of an object that stands for the names of its properties.
pub(crate) const NAMES: &str = "property name";
/// The projection of an iterable that stands for each value it yields.
pub(crate) const ITERATED: &str = "iterator element";
/// What the projection of an iterable starts with that stands for the value it
/// yields at one position, which follows.
pub(crate) const YIELDED: &str = "iterator element ";
/// The projection of a class that stands for what it inherits from its parent.
pub(crate) const INHERITED: &str = "inherited properties";

/// What the projection of an object starts with that stands for either of two
/// properties: `o[c ? "a" : "b"]`. Their names follow, with [`OR`] between them.
pub(crate) const EITHER: &str = "either property ";
pub(crate) const OR: char = '\n';
/// What the name of a plain tag starts with, as the root of a place.
pub(crate) const TAG: &str = "jsx#";

/// A source span as byte offsets, the key bodies are found by.
pub(crate) type Bytes = (u32, u32);

/// One file's MIR with its value moves, and what its rows do not say.
pub(crate) struct ValueMir {
    pub(crate) output: MirOutput,
    pub(crate) syntax: FileSyntax,
    /// The body lowered from each function's span.
    pub(crate) bodies: BTreeMap<Bytes, MirBodyId>,
    /// Bodies whose function fact is another function's: the enclosing one.
    pub(crate) helpers: BTreeSet<MirBodyId>,
}

/// What a body is, beyond a list of operations.
#[derive(Debug, Clone, Default)]
pub(crate) struct BodyShape {
    /// The text its names resolve in: a constructor's own span, not its class.
    pub(crate) scope: Bytes,
    /// `this` and `arguments` are the enclosing function's.
    pub(crate) arrow: bool,
    pub(crate) asynchronous: bool,
    pub(crate) generator: bool,
    pub(crate) uses_arguments: bool,
    /// Each declared parameter's written type.
    pub(crate) parameters: Vec<Option<String>>,
    /// The function has a rest parameter, after every declared one.
    pub(crate) rest: bool,
    pub(crate) role: Role,
    /// The function's own name, and those of the places it is written in.
    pub(crate) names: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Role {
    #[default]
    Function,
    /// The initializer of the class field with this name.
    Field(Option<String>),
    /// Read when the property is read.
    Getter(Option<String>),
    /// Run when the property is written.
    Setter(Option<String>),
}

/// A class: its members run on an object the class creates.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClassShape {
    /// The class's own name, and those of the places it is written in.
    pub(crate) names: Vec<String>,
    pub(crate) derived: bool,
    /// The parent, when it is a name.
    pub(crate) parent: Option<String>,
    pub(crate) constructor: bool,
    /// Initializers of instance fields, and of static fields and blocks.
    pub(crate) fields: Vec<Bytes>,
    pub(crate) statics: Vec<Bytes>,
    pub(crate) methods: Vec<Bytes>,
}

#[derive(Debug, Default)]
pub(crate) struct FileSyntax {
    pub(crate) bodies: BTreeMap<Bytes, BodyShape>,
    pub(crate) classes: BTreeMap<Bytes, ClassShape>,
    /// Calls that create an object.
    pub(crate) constructions: BTreeSet<CallSiteId>,
    /// Method calls on text, a regular expression or an array.
    pub(crate) plain_receivers: BTreeSet<CallSiteId>,
    /// The attributes of tags, by name, or [`SPREAD`] for `{...value}`. The lowering
    /// gives each one with a value a call: the callee is the tag, and the argument
    /// the value.
    pub(crate) attributes: BTreeMap<CallSiteId, String>,
    /// The attributes a page certainly gets as they are written: nothing later in
    /// the tag can replace one, and nothing else gets the tag, which could change it.
    pub(crate) unchanged: BTreeSet<CallSiteId>,
    /// The tags. The lowering gives one that runs a component or a handler a call
    /// with the object of its attributes and children.
    pub(crate) elements: BTreeSet<CallSiteId>,
    /// The functions the file's tags can call to make an element.
    pub(crate) factories: Vec<String>,
    /// The file names `Symbol.iterator`: an object of the program can say itself
    /// what iterating it gives.
    pub(crate) iterates: bool,
    /// Every call and callable written in the file, to find what was not lowered.
    pub(crate) calls: BTreeMap<CallSiteId, Span>,
}

/// Reads a parsed file's shapes.
pub(super) fn read_syntax(program: &Program<'_>, source: &str) -> FileSyntax {
    let mut reader = Reader {
        source,
        out: FileSyntax::default(),
        key: None,
        placed: BTreeMap::new(),
        functions: Vec::new(),
    };
    reader.visit_program(program);
    reader.out.plain_receivers = plain_receivers(program, source);
    let runtime = crate::ts::jsx::Runtime::read(program, source);
    reader.out.factories = runtime.factories.iter().map(ToString::to_string).collect();
    reader.out
}

struct Reader<'s> {
    source: &'s str,
    out: FileSyntax,
    /// The span and role of the member whose function is visited next.
    key: Option<(Span, Role)>,
    /// The names of the places a function or class not visited yet is written in.
    placed: BTreeMap<Bytes, Vec<String>>,
    /// The enclosing functions, outermost first.
    functions: Vec<Bytes>,
}

pub(crate) fn bytes(span: Span) -> Bytes {
    (span.start, span.end)
}

/// A member's name when it is written out.
pub(super) fn property_name(key: &PropertyKey<'_>, computed: bool) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(name) => Some(name.name.to_string()),
        PropertyKey::PrivateIdentifier(name) => Some(format!("#{}", name.name)),
        PropertyKey::StringLiteral(text) => Some(text.value.to_string()),
        PropertyKey::NumericLiteral(number) if !computed => Some(number.value.to_string()),
        _ => None,
    }
}

impl Reader<'_> {
    fn enter(&mut self, span: Span, parameters: Option<&FormalParameters<'_>>) -> &mut BodyShape {
        let (key, role) = self.key.take().unwrap_or_else(|| (span, Role::default()));
        let types = parameters.map_or_else(Vec::new, |parameters| {
            parameters
                .items
                .iter()
                .map(
                    |parameter| match &parameter.type_annotation.as_ref()?.type_annotation {
                        TSType::TSTypeReference(reference) => written_type(&reference.type_name),
                        _ => None,
                    },
                )
                .collect()
        });
        self.functions.push(bytes(key));
        let placed = self.placed.remove(&bytes(span)).unwrap_or_default();
        let shape = self.out.bodies.entry(bytes(key)).or_default();
        shape.scope = bytes(span);
        shape.names.extend(placed);
        shape.role = role;
        shape.parameters = types;
        shape.rest = parameters.is_some_and(|parameters| parameters.rest.is_some());
        shape
    }

    /// Notes the name of the place a function or class is written in.
    fn place(&mut self, name: Option<String>, value: &Expression<'_>) {
        let value = value.get_inner_expression();
        if let (
            Some(name),
            Expression::FunctionExpression(_)
            | Expression::ArrowFunctionExpression(_)
            | Expression::ClassExpression(_),
        ) = (name, value)
        {
            self.placed
                .entry(bytes(value.span()))
                .or_default()
                .push(name);
        }
    }

    /// Notes the attributes of a tag a function returns, by itself or inside of
    /// plain tags. A component can change its children, and a call its arguments.
    fn returned(&mut self, value: &Expression<'_>) {
        match value.get_inner_expression() {
            Expression::JSXElement(element) => self.returned_tag(element),
            Expression::JSXFragment(fragment) => self.returned_children(&fragment.children),
            Expression::ConditionalExpression(choice) => {
                self.returned(&choice.consequent);
                self.returned(&choice.alternate);
            }
            Expression::LogicalExpression(choice) => {
                self.returned(&choice.left);
                self.returned(&choice.right);
            }
            _ => {}
        }
    }

    fn returned_tag(&mut self, element: &JSXElement<'_>) {
        let tag = &element.opening_element;
        let plain = matches!(
            tag.name,
            JSXElementName::Identifier(_) | JSXElementName::NamespacedName(_)
        );
        if !plain {
            return;
        }
        let mut later = BTreeSet::new();
        for attribute in tag.attributes.iter().rev() {
            match attribute {
                JSXAttributeItem::Attribute(attribute) => {
                    if later.insert(attribute_name(&attribute.name)) {
                        let site = call_site_for_span(attribute.span);
                        self.out.unchanged.insert(site);
                    }
                }
                // It can hold any of those before it.
                JSXAttributeItem::SpreadAttribute(_) => break,
            }
        }
        self.returned_children(&element.children);
    }

    fn returned_children(&mut self, children: &[JSXChild<'_>]) {
        for child in children {
            match child {
                JSXChild::Element(element) => self.returned_tag(element),
                JSXChild::Fragment(fragment) => self.returned_children(&fragment.children),
                JSXChild::ExpressionContainer(container) => {
                    if let Some(value) = container.expression.as_expression() {
                        self.returned(value);
                    }
                }
                JSXChild::Spread(_) | JSXChild::Text(_) => {}
            }
        }
    }

    fn call(&mut self, span: Span) -> CallSiteId {
        let site = call_site_for_span(span);
        self.out.calls.insert(site, span);
        site
    }
}

fn attribute_name(name: &JSXAttributeName<'_>) -> String {
    match name {
        JSXAttributeName::Identifier(name) => name.name.to_string(),
        JSXAttributeName::NamespacedName(name) => {
            format!("{}:{}", name.namespace.name, name.name.name)
        }
    }
}

/// A written type's name, with the namespace it is taken from: `Request` or
/// `express.Request`.
fn written_type(name: &TSTypeName<'_>) -> Option<String> {
    match name {
        TSTypeName::IdentifierReference(id) => Some(id.name.to_string()),
        TSTypeName::QualifiedName(name) => {
            let namespace = written_type(&name.left)?;
            Some(format!("{namespace}.{}", name.right.name))
        }
        TSTypeName::ThisExpression(_) => None,
    }
}

impl<'a> Visit<'a> for Reader<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if function.body.is_none() {
            self.key = None;
            return;
        }
        let shape = self.enter(function.span, Some(&function.params));
        let own = function.id.as_ref().map(|id| id.name.to_string());
        shape.names.extend(own);
        shape.asynchronous = function.r#async;
        shape.generator = function.generator;
        walk::walk_function(self, function, flags);
        self.functions.pop();
    }

    fn visit_arrow_function_expression(&mut self, function: &ArrowFunctionExpression<'a>) {
        let shape = self.enter(function.span, Some(&function.params));
        shape.arrow = true;
        shape.asynchronous = function.r#async;
        if let Some(value) = function.get_expression() {
            self.returned(value);
        }
        walk::walk_arrow_function_expression(self, function);
        self.functions.pop();
    }

    fn visit_return_statement(&mut self, statement: &ReturnStatement<'a>) {
        if let Some(value) = &statement.argument {
            self.returned(value);
        }
        walk::walk_return_statement(self, statement);
    }

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        if let Some(value) = &declarator.init {
            let name = declarator.id.get_identifier_name();
            self.place(name.map(|name| name.to_string()), value);
        }
        walk::walk_variable_declarator(self, declarator);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        let operator = assignment.operator;
        if operator.is_assign() || operator.is_logical() {
            self.place(assigned_name(&assignment.left), &assignment.right);
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_export_default_declaration(&mut self, export: &ExportDefaultDeclaration<'a>) {
        let span = match &export.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => Some(function.span),
            ExportDefaultDeclarationKind::ClassDeclaration(class) => Some(class.span),
            _ => None,
        };
        let name = "default".to_string();
        if let Some(span) = span {
            self.placed.entry(bytes(span)).or_default().push(name);
        } else if let Some(value) = export.declaration.as_expression() {
            self.place(Some(name), value);
        }
        walk::walk_export_default_declaration(self, export);
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        let name = || property_name(&property.key, property.computed);
        self.place(name(), &property.value);
        if let Expression::FunctionExpression(function) = &property.value {
            let role = match property.kind {
                PropertyKind::Get => Role::Getter(name()),
                PropertyKind::Set => Role::Setter(name()),
                PropertyKind::Init => Role::Function,
            };
            if property.method {
                self.key = Some((object_method_function_span(property), role));
            } else if role != Role::Function {
                self.key = Some((function.span, role));
            }
            if property.computed {
                let key = self.key.take();
                self.visit_property_key(&property.key);
                self.key = key;
            }
            self.visit_expression(&property.value);
            return;
        }
        walk::walk_object_property(self, property);
    }

    fn visit_class(&mut self, class: &Class<'a>) {
        if class.declare {
            return;
        }
        let own = class.id.as_ref().map(|id| id.name.to_string());
        let mut names = self.placed.remove(&bytes(class.span)).unwrap_or_default();
        names.extend(own);
        let mut shape = ClassShape {
            names,
            derived: class.super_class.is_some(),
            parent: class
                .super_class
                .as_ref()
                .and_then(|parent| parent.get_identifier_reference())
                .map(|parent| parent.name.to_string()),
            ..ClassShape::default()
        };
        self.visit_decorators(&class.decorators);
        if let Some(parent) = &class.super_class {
            self.visit_expression(parent);
        }
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(method) => {
                    if method.computed {
                        self.visit_property_key(&method.key);
                    }
                    self.visit_decorators(&method.decorators);
                    if method.value.body.is_none() {
                        continue;
                    }
                    let name = || property_name(&method.key, method.computed);
                    let (span, role) = match method.kind {
                        MethodDefinitionKind::Constructor => {
                            shape.constructor = true;
                            (class.span, Role::Function)
                        }
                        MethodDefinitionKind::Method => (method.span, Role::Function),
                        MethodDefinitionKind::Get => (method.span, Role::Getter(name())),
                        MethodDefinitionKind::Set => (method.span, Role::Setter(name())),
                    };
                    if method.kind != MethodDefinitionKind::Constructor {
                        shape.methods.push(bytes(span));
                    }
                    self.key = Some((span, role));
                    self.visit_function(&method.value, ScopeFlags::Function);
                }
                ClassElement::StaticBlock(block) => {
                    shape.statics.push(bytes(block.span));
                    self.enter(block.span, None);
                    walk::walk_static_block(self, block);
                    self.functions.pop();
                }
                ClassElement::PropertyDefinition(property) => {
                    if property.computed {
                        self.visit_property_key(&property.key);
                    }
                    self.visit_decorators(&property.decorators);
                    let Some(value) = &property.value else {
                        continue;
                    };
                    let span = property_init_function_span(property);
                    if property.r#static {
                        shape.statics.push(bytes(span));
                    } else {
                        shape.fields.push(bytes(span));
                    }
                    self.key = Some((
                        span,
                        Role::Field(property_name(&property.key, property.computed)),
                    ));
                    self.enter(span, None);
                    if let Some(name) = property_name(&property.key, property.computed) {
                        for class in &shape.names {
                            self.place(Some(format!("{class}.{name}")), value);
                        }
                        self.place(Some(name), value);
                    }
                    self.visit_expression(value);
                    self.functions.pop();
                }
                _ => walk::walk_class_element(self, element),
            }
        }
        self.out.classes.insert(bytes(class.span), shape);
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if id.name != "arguments" {
            return;
        }
        for key in self.functions.iter().rev() {
            let shape = self.out.bodies.entry(*key).or_default();
            shape.uses_arguments = true;
            if !shape.arrow {
                break;
            }
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        self.call(normalized_call_expression_span(self.source, call));
        if let Some((name, value)) = defined_property(call) {
            self.place(Some(name), value);
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, expression: &NewExpression<'a>) {
        let site = self.call(normalized_new_expression_span(self.source, expression));
        self.out.constructions.insert(site);
        walk::walk_new_expression(self, expression);
    }

    fn visit_tagged_template_expression(&mut self, tagged: &TaggedTemplateExpression<'a>) {
        self.call(normalized_tagged_template_span(tagged));
        walk::walk_tagged_template_expression(self, tagged);
    }

    fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
        let name = member.property.name.as_str();
        self.out.iterates |= matches!(name, "iterator" | "asyncIterator");
        walk::walk_static_member_expression(self, member);
    }

    fn visit_jsx_opening_element(&mut self, tag: &JSXOpeningElement<'a>) {
        self.out.elements.insert(call_site_for_span(tag.span));
        walk::walk_jsx_opening_element(self, tag);
    }

    fn visit_jsx_opening_fragment(&mut self, tag: &JSXOpeningFragment) {
        self.out.elements.insert(call_site_for_span(tag.span));
    }

    fn visit_jsx_spread_attribute(&mut self, spread: &JSXSpreadAttribute<'a>) {
        let site = call_site_for_span(spread.span);
        self.out.attributes.insert(site, SPREAD.to_string());
        walk::walk_jsx_spread_attribute(self, spread);
    }

    fn visit_jsx_attribute(&mut self, attribute: &JSXAttribute<'a>) {
        let name = attribute_name(&attribute.name);
        let site = call_site_for_span(attribute.span);
        self.out.attributes.insert(site, name);
        walk::walk_jsx_attribute(self, attribute);
    }

    fn visit_import_expression(&mut self, import: &ImportExpression<'a>) {
        self.call(import.span);
        walk::walk_import_expression(self, import);
    }
}

/// The variable or property an assignment writes, when its name is written out.
fn assigned_name(target: &AssignmentTarget<'_>) -> Option<String> {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => Some(id.name.to_string()),
        AssignmentTarget::StaticMemberExpression(member) => Some(member.property.name.to_string()),
        AssignmentTarget::PrivateFieldExpression(member) => Some(format!("#{}", member.field.name)),
        AssignmentTarget::ComputedMemberExpression(member) => match &member.expression {
            Expression::StringLiteral(text) => Some(text.value.to_string()),
            Expression::NumericLiteral(number) => Some(number.value.to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// The function `Object.defineProperty(o, "name", { value: function () {} })`
/// gives a property, with the property's name.
fn defined_property<'c, 'a>(call: &'c CallExpression<'a>) -> Option<(String, &'c Expression<'a>)> {
    let method = call.callee.as_member_expression()?;
    if method.static_property_name() != Some("defineProperty") {
        return None;
    }
    let [_, name, descriptor] = call.arguments.as_slice() else {
        return None;
    };
    let Expression::StringLiteral(name) = name.as_expression()? else {
        return None;
    };
    let Expression::ObjectExpression(descriptor) = descriptor.as_expression()? else {
        return None;
    };
    let value = descriptor.properties.iter().find_map(|property| {
        let property = property.as_property()?;
        let key = property_name(&property.key, property.computed)?;
        (key == "value").then_some(&property.value)
    })?;
    Some((name.value.to_string(), value))
}

/// Whether an expression assigns a variable while it is evaluated. A value read
/// before it is then not what the variable holds afterwards.
pub(super) fn assigns(expression: &Expression<'_>) -> bool {
    struct Assigns(bool);
    impl<'a> Visit<'a> for Assigns {
        fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
        fn visit_assignment_expression(&mut self, _: &AssignmentExpression<'a>) {
            self.0 = true;
        }
        fn visit_update_expression(&mut self, _: &UpdateExpression<'a>) {
            self.0 = true;
        }
    }
    let mut found = Assigns(false);
    found.visit_expression(expression);
    found.0
}

/// The names `var` declares anywhere in a function, which exist from its start.
pub(super) fn hoisted_names(statements: &[Statement<'_>]) -> Vec<(String, Span)> {
    struct Hoisted(Vec<(String, Span)>);
    impl<'a> Visit<'a> for Hoisted {
        fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
        fn visit_class(&mut self, _: &Class<'a>) {}
        fn visit_expression(&mut self, _: &Expression<'a>) {}
        fn visit_variable_declaration(&mut self, variable: &VariableDeclaration<'a>) {
            if variable.kind.is_var() && !variable.declare {
                for declarator in &variable.declarations {
                    let names = declarator.id.get_binding_identifiers();
                    self.0
                        .extend(names.iter().map(|id| (id.name.to_string(), id.span)));
                }
            }
        }
    }
    let mut hoisted = Hoisted(Vec::new());
    for statement in statements {
        hoisted.visit_statement(statement);
    }
    hoisted.0
}
