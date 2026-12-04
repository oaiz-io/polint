//! The methods a function calls on a parameter on every run that gets past
//! its first statements.
//!
//! A value outside code passes in as a parameter may be an instance it made
//! with any constructor of the package. One that lacks a method the function
//! calls on the parameter unconditionally makes that call throw, so it is
//! not a value the function works with. A read of a field from the
//! parameter is answered from the outside instances that have every such
//! method; the site stays open for the values outside code may pass besides.
//!
//! Unconditional here is syntactic: the calls in the straight-line
//! statements that open the body (expression statements, declarations, and
//! a closing `return` or `throw`), outside `&&`, `||`, `??`, the branches of
//! `?:`, optional chains and nested functions.

use std::collections::BTreeSet;

use oxc_semantic::SymbolId;

use super::*;

/// For each parameter of `params` bound to a plain identifier that is never
/// written, the methods `statements` call on it unconditionally, as fields.
pub(super) fn required_methods(
    params: &FormalParameters<'_>,
    statements: &[Statement<'_>],
    scoping: &Scoping,
) -> Vec<(SymbolId, BTreeSet<Box<str>>)> {
    let tracked: Vec<SymbolId> = params
        .items
        .iter()
        .filter_map(|param| match &param.pattern {
            BindingPattern::BindingIdentifier(identifier) => identifier.symbol_id.get(),
            _ => None,
        })
        .filter(|symbol| {
            !scoping
                .get_resolved_references(*symbol)
                .any(|reference| reference.is_write())
        })
        .collect();
    if tracked.is_empty() {
        return Vec::new();
    }
    let mut calls = Calls {
        tracked: &tracked,
        scoping,
        found: tracked.iter().map(|_| BTreeSet::new()).collect(),
    };
    for statement in statements {
        match statement {
            Statement::ExpressionStatement(statement) => calls.expression(&statement.expression),
            Statement::VariableDeclaration(declaration) => {
                for declarator in &declaration.declarations {
                    if let Some(init) = &declarator.init {
                        calls.expression(init);
                    }
                }
            }
            Statement::ReturnStatement(statement) => {
                if let Some(argument) = &statement.argument {
                    calls.expression(argument);
                }
                break;
            }
            Statement::ThrowStatement(statement) => {
                calls.expression(&statement.argument);
                break;
            }
            // A hoisted declaration runs nothing where it stands.
            Statement::FunctionDeclaration(_) | Statement::EmptyStatement(_) => {}
            _ => break,
        }
    }
    let found = calls.found;
    tracked
        .into_iter()
        .zip(found)
        .filter(|(_, methods)| !methods.is_empty())
        .collect()
}

struct Calls<'s> {
    tracked: &'s [SymbolId],
    scoping: &'s Scoping,
    found: Vec<BTreeSet<Box<str>>>,
}

impl Calls<'_> {
    fn tracked(&self, expression: &Expression<'_>) -> Option<usize> {
        let Expression::Identifier(reference) = expression.get_inner_expression() else {
            return None;
        };
        let symbol = self
            .scoping
            .get_reference(reference.reference_id.get()?)
            .symbol_id()?;
        self.tracked.iter().position(|tracked| *tracked == symbol)
    }

    fn arguments(&mut self, arguments: &[Argument<'_>]) {
        for argument in arguments {
            match argument {
                Argument::SpreadElement(spread) => self.expression(&spread.argument),
                argument => {
                    if let Some(expression) = argument.as_expression() {
                        self.expression(expression);
                    }
                }
            }
        }
    }

    /// Records the calls `expression` makes on every evaluation of it.
    fn expression(&mut self, expression: &Expression<'_>) {
        match expression.get_inner_expression() {
            Expression::CallExpression(call) if !call.optional => {
                if let Expression::StaticMemberExpression(member) =
                    call.callee.get_inner_expression()
                    && !member.optional
                    && let Some(position) = self.tracked(&member.object)
                {
                    self.found[position].insert(format!("exact:{}", member.property.name).into());
                }
                self.expression(&call.callee);
                self.arguments(&call.arguments);
            }
            Expression::NewExpression(new) => {
                self.expression(&new.callee);
                self.arguments(&new.arguments);
            }
            Expression::StaticMemberExpression(member) if !member.optional => {
                self.expression(&member.object);
            }
            Expression::ComputedMemberExpression(member) if !member.optional => {
                self.expression(&member.object);
                self.expression(&member.expression);
            }
            Expression::AssignmentExpression(assignment) => self.expression(&assignment.right),
            Expression::BinaryExpression(binary) => {
                self.expression(&binary.left);
                self.expression(&binary.right);
            }
            // Only the operand evaluated first runs every time.
            Expression::LogicalExpression(logical) => self.expression(&logical.left),
            Expression::ConditionalExpression(conditional) => self.expression(&conditional.test),
            Expression::UnaryExpression(unary) => self.expression(&unary.argument),
            Expression::AwaitExpression(expression) => self.expression(&expression.argument),
            Expression::SequenceExpression(sequence) => {
                for expression in &sequence.expressions {
                    self.expression(expression);
                }
            }
            Expression::TemplateLiteral(template) => {
                for expression in &template.expressions {
                    self.expression(expression);
                }
            }
            Expression::ArrayExpression(array) => {
                for element in &array.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(spread) => {
                            self.expression(&spread.argument);
                        }
                        element => {
                            if let Some(expression) = element.as_expression() {
                                self.expression(expression);
                            }
                        }
                    }
                }
            }
            Expression::ObjectExpression(object) => {
                for property in &object.properties {
                    if let ObjectPropertyKind::ObjectProperty(property) = property
                        && property.kind == PropertyKind::Init
                        && !property.method
                    {
                        self.expression(&property.value);
                    }
                }
            }
            _ => {}
        }
    }
}
