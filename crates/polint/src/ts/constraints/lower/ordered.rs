//! The value a local holds at a read.
//!
//! Rows have no order: every read of a binding holds what any write gave it.
//! A read sees one write alone as long as nothing between them can skip a
//! write, repeat one or run one elsewhere. The lowering visits code in the
//! order it runs, so it keeps the last value written to such a local. Inside a
//! statement that can skip or repeat a write it forgets that value, and a read
//! without a kept value reads the binding. After the statement the local holds
//! its value from before or one written inside, so it keeps the join of those.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use oxc_ast::AstKind;
use oxc_ast::ast::{AssignmentTarget, BindingPattern, VariableDeclarationKind};
use oxc_semantic::{AstNodes, NodeId, Scoping, SymbolId};
use oxc_span::{GetSpan as _, Span};

use super::super::FlowVar;
use super::Lowerer;

/// The writes of the locals whose writes all run in source order: those of a
/// `let` or `var` that only the function declaring it writes, each a plain
/// assignment that is a statement or an operand of one.
#[derive(Default)]
pub(super) struct OrderedWrites {
    /// Where each write starts and the local it writes, ascending.
    writes: Vec<(u32, u32)>,
    locals: Vec<u32>,
}

impl OrderedWrites {
    pub(super) fn new(
        scoping: &Scoping,
        nodes: &AstNodes<'_>,
        excluded: impl Fn(SymbolId) -> bool,
    ) -> Self {
        let mut ordered = Self::default();
        for node in nodes.iter() {
            let AstKind::VariableDeclarator(declarator) = node.kind() else {
                continue;
            };
            let BindingPattern::BindingIdentifier(id) = &declarator.id else {
                continue;
            };
            let Some(symbol) = id.symbol_id.get() else {
                continue;
            };
            let declaration = nodes.parent_id(node.id());
            if !matches!(
                declarator.kind,
                VariableDeclarationKind::Let | VariableDeclarationKind::Var
            ) || scoping.symbol_declaration(symbol) != node.id()
                || !scoping.symbol_redeclarations(symbol).is_empty()
                || matches!(
                    nodes.parent_kind(declaration),
                    AstKind::ForInStatement(_) | AstKind::ForOfStatement(_)
                )
                || excluded(symbol)
            {
                continue;
            }
            let owner = function_of(nodes, node.id());
            let mut writes = Vec::new();
            for reference in scoping.get_resolved_references(symbol) {
                if reference.is_write() {
                    writes.push(ordered_write(nodes, reference.node_id(), owner));
                }
            }
            let Some(writes) = writes.into_iter().collect::<Option<Vec<_>>>() else {
                continue;
            };
            if writes.is_empty() || owner.is_none() {
                continue;
            }
            let local = symbol.index() as u32;
            // `var f;` writes nothing, `let f;` writes undefined.
            if declarator.init.is_some() || declarator.kind == VariableDeclarationKind::Let {
                ordered.writes.push((declarator.span.start, local));
            }
            ordered
                .writes
                .extend(writes.into_iter().map(|start| (start, local)));
            ordered.locals.push(local);
        }
        ordered.writes.sort_unstable();
        ordered.locals.sort_unstable();
        ordered
    }

    fn contains(&self, local: u32) -> bool {
        self.locals.binary_search(&local).is_ok()
    }

    /// The locals written inside `span`, each once.
    fn within(&self, span: Span) -> Vec<u32> {
        let at = |position: u32| self.writes.partition_point(|&(start, _)| start < position);
        let range: Range<usize> = at(span.start)..at(span.end);
        let mut locals: Vec<u32> = self.writes[range].iter().map(|&(_, local)| local).collect();
        locals.sort_unstable();
        locals.dedup();
        locals
    }
}

/// The function or program whose body `node` runs in, if it is one the
/// lowering visits in order. A class member initializer is none.
fn function_of(nodes: &AstNodes<'_>, node: NodeId) -> Option<NodeId> {
    nodes
        .ancestor_ids(node)
        .find(|&id| {
            matches!(
                nodes.kind(id),
                AstKind::Program(_)
                    | AstKind::Function(_)
                    | AstKind::ArrowFunctionExpression(_)
                    | AstKind::StaticBlock(_)
                    | AstKind::PropertyDefinition(_)
                    | AstKind::AccessorProperty(_)
                    | AstKind::TSModuleBlock(_)
            )
        })
        .filter(|&id| {
            matches!(
                nodes.kind(id),
                AstKind::Program(_) | AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
            )
        })
}

/// Where the write through `reference` starts, if it is an assignment
/// statement of `owner`, also behind parentheses, `,`, `&&`, `||`, `??` or
/// `?:`.
fn ordered_write(nodes: &AstNodes<'_>, reference: NodeId, owner: Option<NodeId>) -> Option<u32> {
    let assignment = nodes.parent_id(reference);
    let AstKind::AssignmentExpression(assign) = nodes.kind(assignment) else {
        return None;
    };
    if !assign.operator.is_assign()
        || !matches!(
            &assign.left,
            AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.span == nodes.kind(reference).span()
        )
        || function_of(nodes, assignment) != owner
    {
        return None;
    }
    nodes
        .ancestor_kinds(assignment)
        .find(|kind| {
            !matches!(
                kind,
                AstKind::ParenthesizedExpression(_)
                    | AstKind::SequenceExpression(_)
                    | AstKind::LogicalExpression(_)
                    | AstKind::ConditionalExpression(_)
            )
        })
        .filter(|kind| matches!(kind, AstKind::ExpressionStatement(_)))
        .map(|_| assign.span.start)
}

impl Lowerer<'_> {
    fn values(&mut self) -> &mut BTreeMap<u32, FlowVar> {
        self.frames
            .last_mut()
            .map_or(&mut self.root_values, |frame| &mut frame.values)
    }

    /// The value the last write gave `local`, if every path to this read
    /// passes that write last.
    pub(super) fn last_value(&self, local: u32) -> Option<FlowVar> {
        self.frames
            .last()
            .map_or(&self.root_values, |frame| &frame.values)
            .get(&local)
            .copied()
    }

    pub(super) fn wrote(&mut self, symbol: SymbolId, value: FlowVar) {
        let local = symbol.index() as u32;
        if self.ordered.contains(local) {
            let value = self.keep(local, [value]);
            self.values().insert(local, value);
            self.written.push((local, value));
        }
    }

    /// One of `values` as `local` holds it. A read of it is a read of the
    /// variable, no fresh expression: what the rows know about the variable by
    /// name, such as a field written through it, holds for the read too.
    fn keep(&mut self, local: u32, values: impl IntoIterator<Item = FlowVar>) -> FlowVar {
        let kept = self.temp();
        for value in values {
            self.copy(kept, value);
        }
        self.kept.insert(kept, FlowVar::Local(local));
        kept
    }

    /// Lowers code in `span` that may run any number of its writes, in any
    /// order. However it ends, a local then holds its value from before or one
    /// written here. Without a known value before, it keeps none.
    pub(super) fn around(&mut self, span: Span, lower: impl FnOnce(&mut Self)) {
        let locals = self.ordered.within(span);
        let before = self.exchange(&locals, None);
        let start = self.written.len();
        lower(self);
        let mut possible: BTreeMap<u32, BTreeSet<FlowVar>> = BTreeMap::new();
        for &(local, value) in &self.written[start..] {
            possible.entry(local).or_default().insert(value);
        }
        let mut after = Vec::with_capacity(locals.len());
        for (local, before) in locals.iter().zip(before) {
            after.push(before.map(|before| {
                let mut values = possible.remove(local).unwrap_or_default();
                values.insert(before);
                if values.len() == 1 {
                    return before;
                }
                self.keep(*local, values)
            }));
        }
        self.exchange(&locals, Some(&after));
    }

    /// Code in `span` may have run any number of its writes, or none.
    pub(super) fn forget(&mut self, span: Span) {
        for local in self.ordered.within(span) {
            self.values().remove(&local);
        }
    }

    /// Lowers two alternatives in `span`, one of which runs. A local keeps a
    /// value after them only if it has one on either path.
    pub(super) fn either<A, B>(
        &mut self,
        span: Span,
        first: impl FnOnce(&mut Self) -> A,
        second: impl FnOnce(&mut Self) -> B,
    ) -> (A, B) {
        let written = self.ordered.within(span);
        let before = self.exchange(&written, None);
        let first = first(self);
        let after = self.exchange(&written, Some(&before));
        let second = second(self);
        for (&local, one) in written.iter().zip(after) {
            let joined = match (one, self.last_value(local)) {
                (Some(one), Some(other)) if one == other => Some(one),
                (Some(one), Some(other)) => Some(self.keep(local, [one, other])),
                _ => None,
            };
            match joined {
                Some(value) => self.values().insert(local, value),
                None => self.values().remove(&local),
            };
        }
        (first, second)
    }

    /// The values of `locals`, replaced by `with` if given.
    fn exchange(
        &mut self,
        locals: &[u32],
        with: Option<&[Option<FlowVar>]>,
    ) -> Vec<Option<FlowVar>> {
        let values = self.values();
        let old = locals.iter().map(|local| values.get(local).copied());
        let old = old.collect();
        for (local, value) in locals.iter().zip(with.into_iter().flatten()) {
            match value {
                Some(value) => values.insert(*local, *value),
                None => values.remove(local),
            };
        }
        old
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch looks at the locals it writes, however many others are live.
    #[test]
    fn a_branch_joins_only_the_locals_written_in_it() {
        let joined = |locals: usize| {
            let source: String = (0..locals)
                .map(|n| format!("let f{n} = a; if (globalThis.k) f{n} = b;\n"))
                .collect();
            let file = crate::analysis_api::SourceFile::new(
                crate::internal_core::FileId::from_raw(0),
                "x.js".into(),
                "x.js".to_string(),
                crate::internal_core::Language::TypeScript,
                source.into(),
                "test-hash".to_string(),
            );
            let allocator = oxc_allocator::Allocator::default();
            let parsed = crate::ts::parse::parse_ts_file(&allocator, &file);
            let semantic = oxc_semantic::SemanticBuilder::new()
                .build(parsed.program())
                .semantic;
            let writes = OrderedWrites::new(semantic.scoping(), semantic.nodes(), |_| false);
            semantic
                .nodes()
                .iter()
                .filter(|node| matches!(node.kind(), AstKind::IfStatement(_)))
                .map(|node| writes.within(node.kind().span()).len())
                .sum::<usize>()
        };
        assert_eq!(joined(200), 200);
        assert_eq!(joined(400), 400);
    }
}
