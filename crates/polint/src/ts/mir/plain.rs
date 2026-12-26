//! Which method calls are made on text, a regular expression or an array, by
//! how the file is written. A method of any other object can have the same name
//! and do something else.
//!
//! A name is plain when everything the file binds or assigns to that name is,
//! whatever its scope.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use oxc_ast::ast::{
    AssignmentExpression, AssignmentOperator, AssignmentTarget, BindingPattern, CallExpression,
    CatchParameter, Class, Declaration, Expression, ForOfStatement, ForStatementLeft,
    FormalParameters, Function, ImportDeclarationSpecifier, Program, TSType, TSTypeName,
    TSTypeOperatorOperator, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::ScopeFlags;
use oxc_span::Span;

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
        results: HashMap::new(),
    };
    reader.visit_program(program);
    let Reader { bound, calls, .. } = reader;
    // Who needs each name, and the names that can be any object.
    let mut needed_by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut work = Vec::new();
    for (name, values) in &bound {
        if values.iter().any(Option::is_none) {
            work.push(name.as_str());
        }
        for need in values.iter().flatten().flatten() {
            needed_by.entry(need).or_default().push(name);
            if !bound.contains_key(need) {
                work.push(need);
            }
        }
    }
    let mut any = BTreeSet::new();
    while let Some(name) = work.pop() {
        if any.insert(name) {
            work.extend(needed_by.get(name).into_iter().flatten());
        }
    }
    calls
        .iter()
        .filter(|(_, needs)| {
            needs
                .iter()
                .all(|name| bound.contains_key(name) && !any.contains(name.as_str()))
        })
        .map(|(site, _)| *site)
        .collect()
}

struct Reader<'s> {
    source: &'s str,
    /// What the file gives each name.
    bound: BTreeMap<String, Vec<Needs>>,
    calls: Vec<(CallSiteId, BTreeSet<String>)>,
    /// What each call's result needs, so that a chain of calls is read once.
    results: HashMap<Span, Needs>,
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

impl Reader<'_> {
    fn needs(&mut self, expression: &Expression<'_>) -> Needs {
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
                plain_type(&cast.type_annotation).or_else(|| self.needs(&cast.expression))
            }
            Expression::TSTypeAssertion(cast) => {
                plain_type(&cast.type_annotation).or_else(|| self.needs(&cast.expression))
            }
            Expression::TSNonNullExpression(inner) => self.needs(&inner.expression),
            Expression::TSSatisfiesExpression(inner) => self.needs(&inner.expression),
            Expression::LogicalExpression(logical) => {
                both(self.needs(&logical.left), self.needs(&logical.right))
            }
            Expression::ConditionalExpression(choice) => both(
                self.needs(&choice.consequent),
                self.needs(&choice.alternate),
            ),
            Expression::CallExpression(call) => self.result_needs(call),
            Expression::NewExpression(new) => match &new.callee {
                Expression::Identifier(name) if PLAIN_FUNCTIONS.contains(&name.name.as_str()) => {
                    Some(BTreeSet::new())
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn result_needs(&mut self, call: &CallExpression<'_>) -> Needs {
        if let Some(known) = self.results.get(&call.span) {
            return known.clone();
        }
        let needs = match call.callee.without_parentheses() {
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
                    Some(BTreeSet::new())
                } else if PLAIN_RESULTS.contains(&method) {
                    self.needs(&member.object)
                } else {
                    None
                }
            }
            _ => None,
        };
        self.results.insert(call.span, needs.clone());
        needs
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
            && let Some(needs) = self.needs(member.object())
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
            (None, Some(value)) => self.needs(value),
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
            | AssignmentOperator::LogicalNullish => self.needs(&assignment.right),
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::plain_receivers;
    use crate::ts::parse::parse_ts_source;

    fn plain(source: &str) -> usize {
        let allocator = oxc_allocator::Allocator::default();
        let parsed = parse_ts_source(&allocator, Path::new("app.ts"), source);
        plain_receivers(parsed.program(), source).len()
    }

    #[test]
    fn a_name_is_plain_when_all_it_is_given_is() {
        assert_eq!(plain("const text = \"a\"; text.trim();"), 1);
        assert_eq!(plain("let text = \"a\"; text = make(); text.trim();"), 0);
        assert_eq!(
            plain("function f(text: string) { text.trim().split(\",\").join(); }"),
            3
        );
        assert_eq!(plain("function f(text) { text.trim(); }"), 0);
        assert_eq!(plain("outside.trim();"), 0);
    }

    /// Each name needs the one before it. A pass that reads every name again for
    /// each one it rules out would not end in reasonable time.
    #[test]
    fn a_long_chain_of_names_is_read_once() {
        let names = 20_000;
        let mut chain = String::new();
        for name in 0..names {
            chain.push_str(&format!("const x{} = x{name};\n", name + 1));
        }
        let last = format!("x{names}.trim();");
        assert_eq!(plain(&format!("const x0 = \"a\";\n{chain}{last}")), 1);
        assert_eq!(plain(&format!("function f(x0) {{\n{chain}{last}\n}}")), 0);
    }
}
