//! What each function does with its implicit `arguments`.

use std::collections::BTreeMap;

use oxc_ast::AstKind;
use oxc_semantic::{AstNodes, NodeId, Scoping};
use oxc_span::GetSpan as _;

/// The strongest use a function makes of `arguments`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ArgumentsUse {
    /// Only passed on through `f.apply(x, arguments)`, indexed or measured:
    /// each value keeps its position.
    Forwarded,
    /// Anything else, which can move or replace the values.
    Shared,
    /// Assigned as a whole: the name no longer holds the call's arguments.
    Replaced,
}

/// By the start of each function's span.
pub(super) fn arguments_uses(
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
) -> BTreeMap<u32, ArgumentsUse> {
    let mut uses = BTreeMap::new();
    let references = scoping
        .root_unresolved_references()
        .iter()
        .filter(|(name, _)| name.as_str() == "arguments")
        .flat_map(|(_, references)| references);
    for &reference in references {
        let reference = scoping.get_reference(reference);
        let node = reference.node_id();
        let Some(function) = nodes.ancestor_kinds(node).find_map(|kind| match kind {
            AstKind::Function(function) => Some(function.span.start),
            _ => None,
        }) else {
            continue;
        };
        let found = if reference.is_write() {
            ArgumentsUse::Replaced
        } else if keeps_positions(nodes, node) {
            ArgumentsUse::Forwarded
        } else {
            ArgumentsUse::Shared
        };
        let strongest = uses.entry(function).or_insert(found);
        *strongest = (*strongest).max(found);
    }
    uses
}

fn keeps_positions(nodes: &AstNodes<'_>, node: NodeId) -> bool {
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    let member = match nodes.kind(parent) {
        AstKind::CallExpression(call) => {
            return call
                .arguments
                .get(1)
                .is_some_and(|list| list.span() == span)
                && call
                    .callee
                    .get_inner_expression()
                    .as_member_expression()
                    .is_some_and(|callee| callee.static_property_name() == Some("apply"));
        }
        AstKind::StaticMemberExpression(member) if member.property.name == "length" => member.span,
        AstKind::ComputedMemberExpression(member) if member.object.span() == span => member.span,
        _ => return false,
    };
    match nodes.parent_kind(parent) {
        AstKind::AssignmentExpression(assignment) => assignment.left.span() != member,
        AstKind::CallExpression(call) => call.callee.span() != member,
        AstKind::VariableDeclarator(_)
        | AstKind::BinaryExpression(_)
        | AstKind::LogicalExpression(_)
        | AstKind::ReturnStatement(_)
        | AstKind::ExpressionStatement(_) => true,
        _ => false,
    }
}
