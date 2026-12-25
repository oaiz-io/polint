//! The callback of a reduction, and the seed it starts with.
//!
//! A reducer that merges objects copies the fields of each input into its
//! result (`(a, x) => ({...a, ...x})`). The copies made there are linked to
//! their sources as `Object.assign` links its target, so a read of the merged
//! object finds what the inputs hold. A copy anywhere else keeps the weaker
//! link of an ordinary spread: linking every spread of a program would carry
//! the fields of all its sources into all its copies.

use oxc_ast::AstKind;
use oxc_ast::ast::{BindingPattern, Expression};
use oxc_semantic::{NodeId, SymbolId};
use oxc_span::GetSpan;

use super::Lowerer;
use crate::ts::constraints::platform::{Operation, embedded};

impl Lowerer<'_> {
    /// Whether `node` lies in a function the file passes to a reduction as
    /// its callback, written in the call or through the name it is bound to.
    pub(super) fn in_reducer(&self, node: NodeId) -> bool {
        self.nodes.ancestor_ids(node).any(|function| {
            let name = match self.nodes.kind(function) {
                AstKind::Function(function) => function.id.as_ref(),
                AstKind::ArrowFunctionExpression(_) => None,
                _ => return false,
            };
            let bound = match self.nodes.parent_kind(function) {
                AstKind::VariableDeclarator(declarator) => match &declarator.id {
                    BindingPattern::BindingIdentifier(identifier) => Some(&**identifier),
                    _ => None,
                },
                _ => name,
            };
            self.is_reducer(function)
                || bound
                    .and_then(|identifier| identifier.symbol_id.get())
                    .is_some_and(|symbol| {
                        self.scoping
                            .get_resolved_references(symbol)
                            .any(|reference| self.is_reducer(reference.node_id()))
                    })
        })
    }

    /// Whether `node` is the first argument of a call the platform models as
    /// a reduction.
    fn is_reducer(&self, node: NodeId) -> bool {
        let AstKind::CallExpression(call) = self.nodes.parent_kind(node) else {
            return false;
        };
        let callee = call.callee.get_inner_expression();
        let Some(name) = callee
            .as_member_expression()
            .and_then(|member| member.static_property_name())
        else {
            return false;
        };
        let selector = format!("member:{name}");
        call.arguments
            .first()
            .is_some_and(|argument| argument.span() == self.nodes.kind(node).span())
            && embedded().is_some_and(|platform| {
                platform.methods.iter().any(|method| {
                    matches!(method.operation, Some(Operation::Reduce))
                        && method.names.contains(&selector)
                })
            })
    }

    /// Whether the rows name every value of `expression`: a literal, or a
    /// binding that only ever holds one. Any other value may be an object the
    /// rows have lost track of.
    pub(super) fn names_every_value(&self, expression: &Expression<'_>) -> bool {
        match expression.get_inner_expression() {
            Expression::Identifier(identifier) => {
                crate::ts::reference_symbol(self.scoping, self.nodes, identifier)
                    .is_some_and(|symbol| self.binds_a_literal(symbol))
            }
            literal => is_literal(literal),
        }
    }

    fn binds_a_literal(&self, symbol: SymbolId) -> bool {
        !self.scoping.symbol_is_mutated(symbol)
            && match self.nodes.kind(self.scoping.symbol_declaration(symbol)) {
                AstKind::Function(_) | AstKind::Class(_) => true,
                AstKind::VariableDeclarator(declarator) => {
                    matches!(declarator.id, BindingPattern::BindingIdentifier(_))
                        && declarator
                            .init
                            .as_ref()
                            .is_some_and(|init| is_literal(init.get_inner_expression()))
                }
                _ => false,
            }
    }
}

fn is_literal(expression: &Expression<'_>) -> bool {
    matches!(
        expression,
        Expression::ObjectExpression(_)
            | Expression::ArrayExpression(_)
            | Expression::FunctionExpression(_)
            | Expression::ArrowFunctionExpression(_)
            | Expression::ClassExpression(_)
    )
}
