//! Which method calls are made on text, a regular expression or an array, by
//! how the file is written. A method of any other object can have the same name
//! and do something else.
//!
//! A name is plain when everything the file binds or assigns to that name is,
//! whatever its scope.

use std::collections::{BTreeMap, BTreeSet};

use oxc_ast::ast::{
    AssignmentExpression, AssignmentOperator, AssignmentTarget, BindingPattern, CallExpression,
    CatchParameter, Class, Declaration, Expression, ForInStatement, ForOfStatement,
    ForStatementLeft, FormalParameters, Function, ImportDeclarationSpecifier, Program, TSType,
    TSTypeName, TSTypeOperatorOperator, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::ScopeFlags;

use super::lower::call_site_for_span;
use crate::analysis_neutral::ids::CallSiteId;
use crate::ts::spans::normalized_call_expression_span;

/// Methods of text, regular expressions and arrays that give text or an array.
const PLAIN_RESULTS: &[&str] = &[
    "charAt",
    "concat",
    "entries",
    "filter",
    "flat",
    "flatMap",
    "join",
    "keys",
    "map",
    "match",
    "normalize",
    "padEnd",
    "padStart",
    "repeat",
    "replace",
    "replaceAll",
    "reverse",
    "slice",
    "sort",
    "splice",
    "split",
    "substr",
    "substring",
    "toFixed",
    "toISOString",
    "toLowerCase",
    "toString",
    "toUpperCase",
    "trim",
    "trimEnd",
    "trimStart",
    "values",
];

/// Functions of the language that give text, an array or a regular expression.
const PLAIN_FUNCTIONS: &[&str] = &["Array", "Number", "RegExp", "String"];
const PLAIN_MEMBERS: &[(&str, &[&str])] = &[
    ("Array", &["from", "of"]),
    ("JSON", &["stringify"]),
    ("Object", &["entries", "keys", "values"]),
    ("String", &["fromCharCode", "raw"]),
];

/// The names an expression must find plain to be plain itself, or none when it
/// can be any object.
type Needs = Option<BTreeSet<String>>;

/// The method calls whose receiver is plain.
pub(super) fn plain_receivers(program: &Program<'_>, source: &str) -> BTreeSet<CallSiteId> {
    let mut reader = Reader {
        source,
        bound: BTreeMap::new(),
        calls: Vec::new(),
    };
    reader.visit_program(program);
    let Reader { bound, calls, .. } = reader;
    let mut plain: BTreeSet<&str> = bound
        .iter()
        .filter(|(_, values)| values.iter().all(Option::is_some))
        .map(|(name, _)| name.as_str())
        .collect();
    let holds = |needs: &BTreeSet<String>, plain: &BTreeSet<&str>| {
        needs.iter().all(|name| plain.contains(name.as_str()))
    };
    loop {
        let left: BTreeSet<&str> = plain
            .iter()
            .filter(|name| {
                bound[**name]
                    .iter()
                    .flatten()
                    .all(|needs| holds(needs, &plain))
            })
            .copied()
            .collect();
        if left.len() == plain.len() {
            break;
        }
        plain = left;
    }
    calls
        .into_iter()
        .filter(|(_, needs)| holds(needs, &plain))
        .map(|(site, _)| site)
        .collect()
}

struct Reader<'s> {
    source: &'s str,
    /// What the file gives each name.
    bound: BTreeMap<String, Vec<Needs>>,
    calls: Vec<(CallSiteId, BTreeSet<String>)>,
}

impl Reader<'_> {
    fn bind(&mut self, name: &str, needs: Needs) {
        self.bound.entry(name.to_string()).or_default().push(needs);
    }

    fn bind_pattern(&mut self, pattern: &BindingPattern<'_>, needs: Needs) {
        if let BindingPattern::BindingIdentifier(name) = pattern {
            self.bind(&name.name, needs);
            return;
        }
        for name in pattern.get_binding_identifiers() {
            self.bind(&name.name, None);
        }
    }
}

fn needs(expression: &Expression<'_>) -> Needs {
    match expression.without_parentheses() {
        Expression::StringLiteral(_)
        | Expression::TemplateLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::ArrayExpression(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BinaryExpression(_)
        | Expression::UnaryExpression(_)
        | Expression::UpdateExpression(_) => Some(BTreeSet::new()),
        Expression::Identifier(name) if name.name == "undefined" => Some(BTreeSet::new()),
        Expression::Identifier(name) => Some(BTreeSet::from([name.name.to_string()])),
        Expression::TSAsExpression(cast) => {
            plain_type(&cast.type_annotation).or_else(|| needs(&cast.expression))
        }
        Expression::TSTypeAssertion(cast) => {
            plain_type(&cast.type_annotation).or_else(|| needs(&cast.expression))
        }
        Expression::TSNonNullExpression(inner) => needs(&inner.expression),
        Expression::TSSatisfiesExpression(inner) => needs(&inner.expression),
        Expression::LogicalExpression(logical) => both(needs(&logical.left), needs(&logical.right)),
        Expression::ConditionalExpression(choice) => {
            both(needs(&choice.consequent), needs(&choice.alternate))
        }
        Expression::CallExpression(call) => result_needs(call),
        Expression::NewExpression(new) => match &new.callee {
            Expression::Identifier(name) if PLAIN_FUNCTIONS.contains(&name.name.as_str()) => {
                Some(BTreeSet::new())
            }
            _ => None,
        },
        _ => None,
    }
}

fn result_needs(call: &CallExpression<'_>) -> Needs {
    match call.callee.without_parentheses() {
        Expression::Identifier(name) if PLAIN_FUNCTIONS.contains(&name.name.as_str()) => {
            Some(BTreeSet::new())
        }
        Expression::StaticMemberExpression(member) => {
            let method = member.property.name.as_str();
            if let Expression::Identifier(object) = &member.object
                && PLAIN_MEMBERS
                    .iter()
                    .any(|(name, members)| object.name == *name && members.contains(&method))
            {
                return Some(BTreeSet::new());
            }
            if !PLAIN_RESULTS.contains(&method) {
                return None;
            }
            needs(&member.object)
        }
        _ => None,
    }
}

fn both(left: Needs, right: Needs) -> Needs {
    let mut all = left?;
    all.extend(right?);
    Some(all)
}

/// A written type that is text, a number, a regular expression or an array.
fn plain_type(ty: &TSType<'_>) -> Needs {
    let plain = match ty {
        TSType::TSStringKeyword(_)
        | TSType::TSNumberKeyword(_)
        | TSType::TSBooleanKeyword(_)
        | TSType::TSBigIntKeyword(_)
        | TSType::TSNullKeyword(_)
        | TSType::TSUndefinedKeyword(_)
        | TSType::TSLiteralType(_)
        | TSType::TSTemplateLiteralType(_)
        | TSType::TSArrayType(_)
        | TSType::TSTupleType(_) => true,
        TSType::TSUnionType(union) => {
            return union
                .types
                .iter()
                .map(plain_type)
                .reduce(both)
                .unwrap_or(None);
        }
        TSType::TSParenthesizedType(inner) => return plain_type(&inner.type_annotation),
        TSType::TSTypeOperatorType(operator) => {
            operator.operator == TSTypeOperatorOperator::Readonly
                && plain_type(&operator.type_annotation).is_some()
        }
        TSType::TSTypeReference(reference) => matches!(&reference.type_name,
            TSTypeName::IdentifierReference(name)
                if matches!(name.name.as_str(), "RegExp" | "Array" | "ReadonlyArray")),
        _ => false,
    };
    plain.then(BTreeSet::new)
}

impl<'a> Visit<'a> for Reader<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(member) = call.callee.without_parentheses().as_member_expression()
            && let Some(needs) = needs(member.object())
        {
            let span = normalized_call_expression_span(self.source, call);
            self.calls.push((call_site_for_span(span), needs));
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        let written = declarator.type_annotation.as_ref();
        let needs = match (
            written.and_then(|ty| plain_type(&ty.type_annotation)),
            &declarator.init,
        ) {
            (Some(plain), _) => Some(plain),
            (None, Some(value)) => needs(value),
            // Without a value the assignments say what it is.
            (None, None) => Some(BTreeSet::new()),
        };
        self.bind_pattern(&declarator.id, needs);
        walk::walk_variable_declarator(self, declarator);
    }

    fn visit_for_of_statement(&mut self, statement: &ForOfStatement<'a>) {
        self.bind_loop(&statement.left);
        walk::walk_for_of_statement(self, statement);
    }

    fn visit_for_in_statement(&mut self, statement: &ForInStatement<'a>) {
        // The names of properties are text.
        walk::walk_for_in_statement(self, statement);
    }

    fn visit_formal_parameters(&mut self, parameters: &FormalParameters<'a>) {
        for parameter in &parameters.items {
            let written = parameter.type_annotation.as_ref();
            let needs = written.and_then(|ty| plain_type(&ty.type_annotation));
            self.bind_pattern(&parameter.pattern, needs);
        }
        if let Some(rest) = &parameters.rest {
            self.bind_pattern(&rest.rest.argument, Some(BTreeSet::new()));
        }
        walk::walk_formal_parameters(self, parameters);
    }

    fn visit_catch_parameter(&mut self, parameter: &CatchParameter<'a>) {
        self.bind_pattern(&parameter.pattern, None);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        let value = match assignment.operator {
            AssignmentOperator::Assign
            | AssignmentOperator::LogicalOr
            | AssignmentOperator::LogicalAnd
            | AssignmentOperator::LogicalNullish => needs(&assignment.right),
            _ => Some(BTreeSet::new()),
        };
        self.assign(&assignment.left, value);
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if let Some(name) = &function.id {
            self.bind(&name.name, None);
        }
        walk::walk_function(self, function, flags);
    }

    fn visit_class(&mut self, class: &Class<'a>) {
        if let Some(name) = &class.id {
            self.bind(&name.name, None);
        }
        walk::walk_class(self, class);
    }

    fn visit_import_declaration_specifier(&mut self, specifier: &ImportDeclarationSpecifier<'a>) {
        self.bind(&specifier.local().name, None);
    }

    fn visit_declaration(&mut self, declaration: &Declaration<'a>) {
        if let Some(name) = declaration.id() {
            self.bind(&name.name, None);
        }
        walk::walk_declaration(self, declaration);
    }
}

impl Reader<'_> {
    fn bind_loop(&mut self, left: &ForStatementLeft<'_>) {
        match left {
            ForStatementLeft::VariableDeclaration(variable) => {
                for declarator in &variable.declarations {
                    self.bind_pattern(&declarator.id, None);
                }
            }
            _ => {
                if let Some(target) = left.as_assignment_target() {
                    self.assign(target, None);
                }
            }
        }
    }

    fn assign(&mut self, target: &AssignmentTarget<'_>, value: Needs) {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(name) => self.bind(&name.name, value),
            AssignmentTarget::ArrayAssignmentTarget(_)
            | AssignmentTarget::ObjectAssignmentTarget(_) => {
                let mut names = Assigned(Vec::new());
                names.visit_assignment_target(target);
                for name in names.0 {
                    self.bind(&name, None);
                }
            }
            _ => {}
        }
    }
}

/// The names a destructuring assignment writes. Names it only reads are taken
/// for written too, which leaves them unknown.
struct Assigned(Vec<String>);

impl<'a> Visit<'a> for Assigned {
    fn visit_identifier_reference(&mut self, name: &oxc_ast::ast::IdentifierReference<'a>) {
        self.0.push(name.name.to_string());
    }
}
