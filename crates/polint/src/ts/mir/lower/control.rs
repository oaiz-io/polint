//! Structured control transfers during TS lowering. Labels are body-local
//! and are materialized as MIR blocks only after places have been interned.
use super::*;
use crate::internal_core::StableKeyInterner;
use oxc_ast::ast::{ForStatementLeft, SwitchStatement, TryStatement};
use oxc_span::Span as OxcSpan;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Label(u32);

#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    Label(Label),
    Jump(Label, Option<JumpKind>),
    MayJump(Label, JumpKind),
    MayThrow,
    Handler(Option<Label>),
}

#[derive(Default)]
pub(super) struct Control {
    next: u32,
    breaks: Vec<Label>,
    continues: Vec<Label>,
    named: Vec<NamedTarget>,
    pub(super) cleanups: Vec<Cleanup>,
    pub(super) short_circuit: Option<Label>,
    pub(super) handler: Option<Label>,
}

struct NamedTarget {
    name: String,
    exit: Label,
    loop_depth: Option<usize>,
}

pub(super) struct Cleanup {
    entry: Label,
    resumes: BTreeSet<Label>,
}

impl Control {
    pub(super) fn break_target(&self, name: Option<&str>) -> Option<Label> {
        match name {
            None => self.breaks.last().copied(),
            Some(name) => self
                .named
                .iter()
                .rev()
                .find(|t| t.name == name)
                .map(|t| t.exit),
        }
    }

    pub(super) fn continue_target(&self, name: Option<&str>) -> Option<Label> {
        match name {
            None => self.continues.last().copied(),
            Some(name) => {
                let target = self.named.iter().rev().find(|t| t.name == name)?;
                self.continues.get(target.loop_depth?).copied()
            }
        }
    }

    pub(super) fn label(&mut self) -> Label {
        let label = Label(self.next);
        self.next += 1;
        label
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct OrderBoundary {
    branch: Option<Label>,
    entry: Option<Label>,
}

impl FunctionLowering<'_> {
    /// Share each expression's call sites between two evaluation orders.
    /// The ordinary order falls through. At each boundary add an alternative
    /// successor only if the other order visits a different expression next.
    pub(super) fn alternate_order(&mut self, order: Vec<usize>) -> Vec<OrderBoundary> {
        let end = order.len();
        let mut boundaries = vec![OrderBoundary::default(); end + 1];
        let mut from = 0;
        for to in order.into_iter().chain([end]) {
            if from != to {
                let target = self.control.label();
                boundaries[from].branch = Some(target);
                boundaries[to].entry = Some(target);
            }
            from = to + 1;
        }
        boundaries
    }

    pub(super) fn jsx_order_boundary(
        &self,
        interner: &StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: OxcSpan,
        boundary: &OrderBoundary,
    ) {
        // All transfers depend on the same JSX transform. Mixing their
        // successors would admit paths skipping the key or the props.
        if let Some(target) = boundary.branch {
            self.step(
                interner,
                operations,
                span,
                Step::MayJump(target, JumpKind::DeferredOrder),
            );
        }
        if let Some(label) = boundary.entry {
            self.step(interner, operations, span, Step::Label(label));
        }
    }

    pub(super) fn order_boundary(
        &self,
        interner: &StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: OxcSpan,
        boundary: &OrderBoundary,
    ) {
        // An incoming jump must land after the outgoing branch.
        if let Some(target) = boundary.branch {
            self.push_branch(interner, operations, span, ControlShape::Guard(target));
        }
        if let Some(label) = boundary.entry {
            self.step(interner, operations, span, Step::Label(label));
        }
    }

    pub(super) fn step(
        &self,
        interner: &StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: OxcSpan,
        step: Step,
    ) {
        self.push_operation(
            interner,
            operations,
            span,
            OperationKindDraft::Step(step),
            MirStatus::Partial,
        );
    }

    pub(super) fn implicit_throw(
        &self,
        interner: &StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: OxcSpan,
    ) {
        self.step(interner, operations, span, Step::MayThrow);
    }

    /// The target of a loop or switch is allocated on entry. Only cleanups
    /// entered after that point are crossed. A return leaves every region.
    pub(super) fn jump_out(
        &mut self,
        interner: &StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: OxcSpan,
        target: Label,
        kind: JumpKind,
    ) {
        let mut next = target;
        for cleanup in &mut self.control.cleanups {
            if kind == JumpKind::Finally || target < cleanup.entry {
                cleanup.resumes.insert(next);
                next = cleanup.entry;
            }
        }
        self.step(interner, operations, span, Step::Jump(next, Some(kind)));
    }

    pub(super) fn lower_labeled(
        &mut self,
        interner: &StableKeyInterner,
        statement: &Statement<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let start = self.control.named.len();
        let exit = self.control.label();
        let mut body = statement;
        while let Statement::LabeledStatement(label) = body {
            self.control.named.push(NamedTarget {
                name: label.label.name.to_string(),
                exit,
                loop_depth: None,
            });
            body = &label.body;
        }
        // Every label in a chain names the same iteration, even if a
        // nested switch or another loop intervenes before the continue.
        if body.is_iteration_statement() {
            for target in &mut self.control.named[start..] {
                target.loop_depth = Some(self.control.continues.len());
            }
        }
        self.lower_statement(interner, body, places, operations, unsupported);
        self.control.named.truncate(start);
        self.step(interner, operations, statement.span(), Step::Label(exit));
    }

    pub(super) fn lower_loop(
        &mut self,
        interner: &StableKeyInterner,
        statement: &Statement<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let span = statement.span();
        let exit = self.control.label();
        // An abrupt exit closes the iterator. Its return method can throw
        // after any finalizers in the body, even with no enclosing handler.
        // Allocate the loop head inside this region so continue stays in it.
        let close = matches!(statement, Statement::ForOfStatement(_));
        if close {
            let entry = self.control.label();
            self.control.cleanups.push(Cleanup {
                entry,
                resumes: BTreeSet::new(),
            });
        }
        let head = self.control.label();
        let next = match statement {
            Statement::DoWhileStatement(_) | Statement::ForStatement(_) => self.control.label(),
            _ => head,
        };
        self.control.breaks.push(exit);
        self.control.continues.push(next);
        let mut element = None;
        let (body, test, left) = match statement {
            Statement::WhileStatement(s) => (&s.body, Some(&s.test), None),
            Statement::DoWhileStatement(s) => (&s.body, None, None),
            Statement::ForStatement(s) => {
                if let Some(init) = &s.init {
                    self.lower_for_statement_init(interner, init, places, operations, unsupported);
                }
                (&s.body, s.test.as_ref(), None)
            }
            Statement::ForOfStatement(s) => {
                // Evaluate the source once. The wildcard element projection
                // leaves iteration order and custom iterator results open.
                if let Some(mut iterable) = self.lower_expression(
                    interner,
                    &s.right,
                    places,
                    operations,
                    unsupported,
                    false,
                ) {
                    iterable.projections.push(iterated());
                    iterable.key = self.insert_shape(places, &iterable);
                    element = Some(iterable);
                }
                (&s.body, None, Some(&s.left))
            }
            Statement::ForInStatement(s) => {
                self.push_unsupported(
                    interner,
                    operations,
                    unsupported,
                    span,
                    "for-in",
                    (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                );
                let object = self.lower_expression(
                    interner,
                    &s.right,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                element = self.part(places, object.as_ref(), names());
                (&s.body, None, Some(&s.left))
            }
            _ => unreachable!("only loop statements reach this method"),
        };
        self.step(interner, operations, span, Step::Label(head));
        if let Some(test) = test {
            self.lower_expression(interner, test, places, operations, unsupported, false);
            self.push_branch(interner, operations, test.span(), ControlShape::Guard(exit));
        }
        if let Some(left) = left {
            self.implicit_throw(interner, operations, span);
            if matches!(statement, Statement::ForOfStatement(s) if s.r#await) {
                self.push_operation(
                    interner,
                    operations,
                    span,
                    OperationKindDraft::Suspend {
                        kind: SuspendKind::Await,
                        value: element
                            .as_ref()
                            .map(|shape| ValueDraft::PlaceKey(shape.key.clone())),
                    },
                    MirStatus::Partial,
                );
            }
            self.push_branch(interner, operations, span, ControlShape::Guard(exit));
            if matches!(statement, Statement::ForOfStatement(s) if s.r#await) && self.values {
                element = self.part(places, element.as_ref(), PlaceProjection::AwaitResult);
            }
            let value = moved(element.as_ref(), "iteration value");
            match left {
                ForStatementLeft::VariableDeclaration(variable) => {
                    for declarator in &variable.declarations {
                        if let Some(name) = binding_identifier_name(&declarator.id) {
                            let key = self.insert_local(
                                places,
                                &name,
                                declarator.span,
                                !variable.kind.is_var(),
                                None,
                            );
                            self.push_assign(
                                interner,
                                operations,
                                declarator.span,
                                key,
                                value.clone(),
                                AssignMode::DeclarationBinding,
                            );
                        } else if self.values {
                            for id in declarator.id.get_binding_identifiers() {
                                let lexical = !variable.kind.is_var();
                                self.insert_local(places, &id.name, id.span, lexical, None);
                            }
                            self.lower_binding_pattern_expressions(
                                interner,
                                &declarator.id,
                                element.clone(),
                                places,
                                operations,
                                unsupported,
                            );
                        } else {
                            self.lower_variable_declarator(
                                interner,
                                declarator,
                                places,
                                operations,
                                unsupported,
                            );
                        }
                    }
                }
                _ => {
                    if let Some(target) = self.assignment_target_shape(
                        interner,
                        left.to_assignment_target(),
                        element.clone(),
                        places,
                        operations,
                        unsupported,
                    ) {
                        if !target.projections.is_empty()
                            || assignment_identifier(left.to_assignment_target()).is_some_and(
                                |id| (self.bindings.access_may_throw)(BindingAccess::Write(id)),
                            )
                        {
                            self.implicit_throw(interner, operations, left.span());
                        }
                        let mode = if target.projections.is_empty() {
                            AssignMode::Overwrite
                        } else {
                            AssignMode::ProjectionMutation
                        };
                        self.push_assign(
                            interner,
                            operations,
                            left.span(),
                            target.key,
                            value,
                            mode,
                        );
                    }
                }
            }
        }
        self.lower_statement(interner, body, places, operations, unsupported);
        if next != head {
            self.step(interner, operations, span, Step::Label(next));
        }
        match statement {
            Statement::DoWhileStatement(s) => {
                self.lower_expression(interner, &s.test, places, operations, unsupported, false);
                self.push_branch(
                    interner,
                    operations,
                    s.test.span(),
                    ControlShape::Guard(exit),
                );
            }
            Statement::ForStatement(s) => {
                if let Some(update) = &s.update {
                    self.lower_expression(interner, update, places, operations, unsupported, false);
                }
            }
            _ => {}
        }
        self.step(interner, operations, span, Step::Jump(head, None));
        if close {
            let cleanup = self.control.cleanups.pop().expect("iterator close region");
            if !cleanup.resumes.is_empty() {
                self.step(interner, operations, span, Step::Label(cleanup.entry));
                for target in cleanup.resumes {
                    self.step(
                        interner,
                        operations,
                        span,
                        Step::MayJump(target, JumpKind::Cleanup),
                    );
                }
                // Failed close unwinds to the current handler or leaves the
                // function when there is none, just like an explicit throw.
                self.push_operation(
                    interner,
                    operations,
                    span,
                    OperationKindDraft::Throw { value: None },
                    MirStatus::Partial,
                );
            }
        }
        self.step(interner, operations, span, Step::Label(exit));
        self.control.breaks.pop();
        self.control.continues.pop();
    }

    pub(super) fn lower_switch(
        &mut self,
        interner: &StableKeyInterner,
        switch: &SwitchStatement<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let exit = self.control.label();
        self.control.breaks.push(exit);
        let discriminant = self.lower_expression(
            interner,
            &switch.discriminant,
            places,
            operations,
            unsupported,
            false,
        );
        // The discriminant runs outside the switch scope. All tests
        // and arms then share a single set of block declarations.
        for case in &switch.cases {
            self.predeclare_block(&case.consequent, places);
        }
        let mut default = exit;
        let mut labels = Vec::with_capacity(switch.cases.len());
        // Test in order, then lay the arms out consecutively for fallthrough.
        // The default arm can appear before the last test.
        for case in &switch.cases {
            let label = self.control.label();
            labels.push(label);
            if let Some(test) = &case.test {
                self.lower_expression(interner, test, places, operations, unsupported, false);
                self.push_branch_with_predicate(
                    interner,
                    operations,
                    test.span(),
                    ControlShape::Case(label),
                    discriminant.as_ref().map(|shape| shape.key.clone()),
                    None,
                );
            } else {
                default = label;
            }
        }
        self.step(interner, operations, switch.span, Step::Jump(default, None));
        for (case, label) in switch.cases.iter().zip(labels) {
            self.step(interner, operations, case.span, Step::Label(label));
            for statement in &case.consequent {
                self.lower_statement(interner, statement, places, operations, unsupported);
            }
        }
        self.step(interner, operations, switch.span, Step::Label(exit));
        self.control.breaks.pop();
    }

    pub(super) fn lower_try(
        &mut self,
        interner: &StableKeyInterner,
        statement: &TryStatement<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let span = statement.span;
        let outer = self.control.handler;
        let exit = self.control.label();
        let catch = statement.handler.as_ref().map(|_| self.control.label());
        let mut normal = Step::Jump(exit, None);
        let mut failure = outer;
        if statement.finalizer.is_some() {
            let entry = self.control.label();
            let rethrow = self.control.label();
            self.control.cleanups.push(Cleanup {
                entry,
                resumes: BTreeSet::new(),
            });
            normal = Step::Jump(entry, Some(JumpKind::Finally));
            failure = Some(rethrow);
        }
        let handler = catch.or(failure);
        self.control.handler = handler;
        self.step(interner, operations, span, Step::Handler(handler));
        // A handler is reachable from throwing operations, not from
        // entering the protected region. A bypass here would incorrectly
        // refute dominance of the first call in the block.
        let scope = self.lexical.len();
        self.lower_statements(
            interner,
            &statement.block.body,
            places,
            operations,
            unsupported,
        );
        self.restore_bindings(scope);
        self.step(interner, operations, span, normal);
        if let (Some(label), Some(handler)) = (catch, &statement.handler) {
            self.control.handler = failure;
            self.step(interner, operations, span, Step::Handler(failure));
            self.step(interner, operations, span, Step::Label(label));
            if let Some(param) = &handler.param {
                if let Some(name) = binding_identifier_name(&param.pattern) {
                    let key = self.insert_local(places, &name, param.span, true, None);
                    self.push_assign(
                        interner,
                        operations,
                        param.span,
                        key,
                        ValueDraft::Unknown {
                            evidence: "caught exception".into(),
                        },
                        AssignMode::DeclarationBinding,
                    );
                } else {
                    for id in param.pattern.get_binding_identifiers() {
                        self.insert_local(places, &id.name, id.span, true, None);
                    }
                    self.lower_binding_pattern_expressions(
                        interner,
                        &param.pattern,
                        None,
                        places,
                        operations,
                        unsupported,
                    );
                    self.push_unsupported(
                        interner,
                        operations,
                        unsupported,
                        param.span,
                        "catch destructuring",
                        (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                    );
                }
            }
            self.lower_statements(
                interner,
                &handler.body.body,
                places,
                operations,
                unsupported,
            );
            self.restore_bindings(scope);
            self.step(interner, operations, span, normal);
        }
        self.control.handler = outer;
        self.step(interner, operations, span, Step::Handler(outer));
        if let Some(finalizer) = &statement.finalizer {
            let cleanup = self.control.cleanups.pop().expect("finalizer has an entry");
            let rethrow = failure.expect("finalizer has an exception path");
            self.step(interner, operations, span, Step::Label(rethrow));
            self.step(interner, operations, span, normal);
            self.step(interner, operations, span, Step::Label(cleanup.entry));
            self.lower_statements(interner, &finalizer.body, places, operations, unsupported);
            self.restore_bindings(scope);
            // The finalizer runs once. Without tracking a pending completion
            // value, resume conservatively along every incoming completion.
            for target in cleanup.resumes {
                self.step(
                    interner,
                    operations,
                    span,
                    Step::MayJump(target, JumpKind::Cleanup),
                );
            }
            self.step(
                interner,
                operations,
                span,
                Step::MayJump(exit, JumpKind::Cleanup),
            );
            self.push_operation(
                interner,
                operations,
                span,
                OperationKindDraft::Throw { value: None },
                MirStatus::Partial,
            );
        }
        self.step(interner, operations, span, Step::Label(exit));
    }
}
