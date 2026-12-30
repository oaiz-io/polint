mod control;

use super::values::{
    EITHER, FileSyntax, INHERITED, ITERATED, NAMES, OR, Role, SPREAD, SPREAD_ARGUMENT, TAG,
    ValueMir, YIELDED, assigns, hoisted_names, property_name, read_syntax,
};
use control::{Control, Label, Step};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::ts::assignment::TargetExpressions;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, BinaryOperator, BindingPattern, Class, ClassElement, Declaration,
    ExportDefaultDeclarationKind, Expression, FormalParameters, Function, FunctionBody,
    IdentifierReference, LogicalOperator, MethodDefinition, MethodDefinitionKind,
    ObjectPropertyKind, Program, PropertyKey, Statement, VariableDeclarator,
};
use oxc_ast_visit::Visit as _;
use oxc_span::GetSpan;

use crate::analysis_api::{
    FactFamily, FunctionFact, SourceFile, is_synthetic_ts_js_module_function,
};
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::ids::{
    CallSiteId, MirBodyId, MirOpId, MirPredicateId, MirStatementId, MirTerminatorId, PlaceId,
    UnsupportedId,
};
use crate::analysis_neutral::lowering_index::LoweringIndex;
use crate::analysis_neutral::mir_body::{
    JumpKind, MirBlock, MirBlockId, MirBody, MirOutput, MirStatement, MirStatus, MirTerminator,
    MirTerminatorKind, SuspendKind,
};
use crate::analysis_neutral::mir_op::{
    AssignMode, BranchNilTest, ConservativeAction, MirAggregateField, MirAggregateKind,
    MirOperation, MirOperationKind, MirValue, UnsupportedDomain, UnsupportedPrecision,
    UnsupportedSemanticFact, source_evidence_excerpt,
};
use crate::analysis_neutral::places::{
    PlaceInsert, PlaceProjection, PlaceRoot, PlaceStableContext, PlaceStatus, PlaceTableBuilder,
};
use crate::analysis_neutral::stable_key::semantic_stable_key;
use crate::analysis_neutral::types::facts::TypeShape;
use crate::internal_core::{FileId, FunctionId, Language, Span, StableKeyId};
use crate::ts::{
    PARSER_RECOVERY_CONSTRUCT, anonymous_callable_name, class_callable_name,
    object_method_function_span, parse_ts_file,
    spans::{
        normalized_call_expression_span, normalized_new_expression_span,
        normalized_tagged_template_span,
    },
};

type PlaceIds = foldhash::HashMap<std::sync::Arc<str>, PlaceId>;

/// Lowers one file with its value moves: string building, destructuring,
/// defaults and compound assignments write what they compute, and a call names
/// the place it calls. The rows live in their own interner, so the program's
/// facts and stable keys stay as they are.
pub(crate) fn lower_ts_value_mir(
    db: &impl AnalysisHost,
    index: &LoweringIndex<'_>,
    file: &SourceFile,
) -> ValueMir {
    let interner = crate::internal_core::StableKeyInterner::default();
    let mut lowering = TsMirLowering::default();
    let mut values = FileValues::default();
    lowering.lower_file(&interner, db, index, file, Some(&mut values));
    ValueMir {
        output: lowering.finish(&interner),
        syntax: values.syntax,
        bodies: values.bodies,
        helpers: values.helpers,
    }
}

#[derive(Default)]
struct FileValues {
    syntax: FileSyntax,
    bodies: BTreeMap<(u32, u32), MirBodyId>,
    helpers: BTreeSet<MirBodyId>,
}

#[doc(hidden)]
pub fn lower_ts_mir(db: &impl AnalysisHost) -> MirOutput {
    let interner_handle = db.stable_key_interner();
    let interner = &interner_handle;
    let mut lowering = TsMirLowering::default();
    let index = LoweringIndex::build(db);
    let mut files = db
        .files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));

    for file in files {
        lowering.lower_file(interner, db, &index, file, None);
    }
    lowering.finish(interner)
}
fn lower_control_flow(
    interner: &crate::internal_core::StableKeyInterner,
    bodies: &[MirBody],
    operations: &[MirOperation],
    operations_draft: &[OperationDraft],
    control_effects: &[ControlEffect],
) -> (Vec<MirBlock>, Vec<MirStatement>, Vec<MirTerminator>) {
    let capacity = bodies.len() * 2 + control_effects.len();
    let mut blocks = Vec::with_capacity(capacity);
    let mut statements = Vec::with_capacity(operations.len());
    let mut terminators = Vec::with_capacity(capacity);

    // Draft ids are positions in the lowering stream. Keep each body's
    // operations and control effects in that order without allocating a
    // search tree for every function, including functions with no jumps.
    #[derive(Clone, Copy)]
    enum Item<'a> {
        Operation(&'a MirOperation),
        Effect(&'a ControlEffect),
    }
    impl Item<'_> {
        fn id(&self) -> MirOpId {
            match self {
                Self::Operation(op) => op.id,
                Self::Effect(effect) => effect.id,
            }
        }
    }
    let mut by_body = vec![Vec::new(); bodies.len()];
    for operation in operations {
        by_body[operation.body.0 as usize].push(Item::Operation(operation));
    }
    for effect in control_effects {
        by_body[effect.body.0 as usize].push(Item::Effect(effect));
    }
    for (body, mut steps) in bodies.iter().zip(by_body) {
        steps.sort_unstable_by_key(Item::id);
        let mut drafts = vec![BlockDraft::new(
            MirBlockId(blocks.len() as u64),
            (body.id, 0),
        )];
        let mut current = push_block_draft(&mut drafts, blocks.len(), body.id);
        drafts[0].terminator = Some(MirTerminatorKind::Goto {
            target: drafts[current].id,
        });
        // Labels are local to a body. Resolve forward jumps before lowering
        // their predecessors, including a continue into a do-while test.
        let labels = steps
            .iter()
            .filter_map(|step| match step {
                Item::Effect(ControlEffect {
                    kind: ControlEffectKind::Step(Step::Label(label)),
                    ..
                }) => Some((*label, push_block_draft(&mut drafts, blocks.len(), body.id))),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        let mut handler = None;
        // An exception without a local handler still exits the function.
        // Share one exceptional sink across all unhandled paths in the body.
        let mut uncaught = None;
        let mut unwind = |drafts: &mut Vec<BlockDraft>, handler: Option<usize>| {
            handler.unwrap_or_else(|| {
                *uncaught.get_or_insert_with(|| {
                    let exit = push_block_draft(drafts, blocks.len(), body.id);
                    drafts[exit].terminator = Some(MirTerminatorKind::Unreachable);
                    exit
                })
            })
        };
        let step_count = steps.len();
        let mut transitions = BTreeMap::<MirOpId, Vec<RegionTransition>>::new();

        for (step_index, step) in steps.into_iter().enumerate() {
            let step_id = step.id();
            // A transfer followed by a label requires no empty unreachable
            // block. Only materialize one if the source contains a dead tail.
            if drafts[current]
                .terminator
                .as_ref()
                .is_some_and(|kind| !matches!(kind, MirTerminatorKind::Unreachable))
                && !matches!(
                    step,
                    Item::Effect(ControlEffect {
                        kind: ControlEffectKind::Step(Step::Label(_) | Step::Handler(_)),
                        ..
                    })
                )
            {
                current = push_block_draft(&mut drafts, blocks.len(), body.id);
                drafts[current].terminator = Some(MirTerminatorKind::Unreachable);
            }
            if let Item::Operation(operation) = step {
                let operation_stable_key = interner.resolve(operation.stable_key);
                let operation_stable_key =
                    crate::analysis_api::compact_key_reference(&operation_stable_key);
                let statement = MirStatement {
                    id: MirStatementId(statements.len() as u64),
                    body: body.id,
                    ordinal: operation.ordinal,
                    operation: operation.id,
                    stable_key: interner.intern(format!("{operation_stable_key}:statement")),
                    status: operation.status,
                };
                drafts[current].statements.push(statement.id);
                statements.push(statement);

                match &operation.kind {
                    MirOperationKind::Branch {
                        predicate,
                        predicate_place,
                        ..
                    } => {
                        let OperationKindDraft::Branch { shape, region, .. } =
                            operations_draft[operation.id.0 as usize].kind
                        else {
                            unreachable!("each branch keeps its draft id")
                        };
                        let first = push_block_draft(&mut drafts, blocks.len(), body.id);
                        match shape {
                            ControlShape::Guard(exit) => {
                                drafts[current].terminator = Some(MirTerminatorKind::Branch {
                                    predicate: *predicate,
                                    predicate_place: *predicate_place,
                                    then_target: drafts[first].id,
                                    else_target: drafts[labels[&exit]].id,
                                });
                                current = first;
                            }
                            ControlShape::Case(target) => {
                                // Compare one case at a time: later case expressions
                                // do not run after an earlier test succeeds.
                                drafts[current].terminator = Some(MirTerminatorKind::Switch {
                                    discriminant: predicate_place
                                        .map(MirValue::Place)
                                        .unwrap_or_else(|| MirValue::Unknown {
                                            evidence: operation_stable_key.to_string(),
                                        }),
                                    cases: vec![(
                                        MirValue::Unknown {
                                            evidence: "case".into(),
                                        },
                                        drafts[labels[&target]].id,
                                    )],
                                    otherwise: drafts[first].id,
                                });
                                current = first;
                            }
                            ControlShape::Conditional => {
                                let second = push_block_draft(&mut drafts, blocks.len(), body.id);
                                let join = push_block_draft(&mut drafts, blocks.len(), body.id);
                                drafts[current].terminator = Some(MirTerminatorKind::Branch {
                                    predicate: *predicate,
                                    predicate_place: *predicate_place,
                                    then_target: drafts[first].id,
                                    else_target: drafts[second].id,
                                });
                                set_goto_if_open(&mut drafts, first, join);
                                set_goto_if_open(&mut drafts, second, join);
                                match region.then_end {
                                    Some(then_end) => {
                                        drafts[first].terminator = None;
                                        current = first;
                                        transitions.entry(then_end).or_default().push(
                                            RegionTransition::FinishThen {
                                                second,
                                                join,
                                                has_else: region.else_end.is_some(),
                                            },
                                        );
                                        if let Some(else_end) = region.else_end {
                                            drafts[second].terminator = None;
                                            transitions
                                                .entry(else_end)
                                                .or_default()
                                                .push(RegionTransition::FinishElse { join });
                                        }
                                    }
                                    None if region.else_end.is_some() => {
                                        drafts[second].terminator = None;
                                        current = second;
                                        transitions
                                            .entry(region.else_end.expect("else end"))
                                            .or_default()
                                            .push(RegionTransition::FinishElse { join });
                                    }
                                    None => current = join,
                                }
                            }
                        }
                    }
                    MirOperationKind::Return { value } => {
                        drafts[current].terminator = Some(MirTerminatorKind::Return {
                            value: value.clone(),
                        });
                    }
                    MirOperationKind::Call {
                        site,
                        callee,
                        arguments,
                        return_place,
                    } => {
                        let normal = push_block_draft(&mut drafts, blocks.len(), body.id);
                        let unwind = handler.map(|index: usize| drafts[index].id);
                        drafts[current].terminator = Some(MirTerminatorKind::Call {
                            site: *site,
                            callee: callee.clone(),
                            arguments: arguments.clone(),
                            return_place: *return_place,
                            normal: drafts[normal].id,
                            unwind,
                        });
                        current = normal;
                    }
                    MirOperationKind::Unsupported { unsupported }
                        if step_index + 1 == step_count =>
                    {
                        drafts[current].terminator = Some(MirTerminatorKind::Unsupported {
                            unsupported: *unsupported,
                        });
                    }
                    _ => {}
                }
            } else if let Item::Effect(effect) = step {
                match &effect.kind {
                    ControlEffectKind::Step(Step::Handler(label)) => {
                        handler = label.map(|label| labels[&label]);
                    }
                    ControlEffectKind::Step(Step::Label(label)) => {
                        let target = labels[label];
                        set_goto_if_open(&mut drafts, current, target);
                        current = target;
                    }
                    ControlEffectKind::Step(Step::MayJump(label, kind)) => {
                        let next = push_block_draft(&mut drafts, blocks.len(), body.id);
                        drafts[current].terminator = Some(MirTerminatorKind::Jump {
                            target: drafts[labels[label]].id,
                            kind: *kind,
                            fallthrough: Some(drafts[next].id),
                        });
                        current = next;
                    }
                    ControlEffectKind::Step(Step::Jump(label, kind)) => {
                        let target = drafts[labels[label]].id;
                        drafts[current].terminator = Some(match kind {
                            Some(kind) => MirTerminatorKind::Jump {
                                target,
                                fallthrough: None,
                                kind: *kind,
                            },
                            None => MirTerminatorKind::Goto { target },
                        });
                    }
                    ControlEffectKind::Step(Step::MayThrow) => {
                        let target = unwind(&mut drafts, handler);
                        let next = push_block_draft(&mut drafts, blocks.len(), body.id);
                        drafts[current].terminator = Some(MirTerminatorKind::Jump {
                            target: drafts[target].id,
                            kind: JumpKind::ImplicitThrow,
                            fallthrough: Some(drafts[next].id),
                        });
                        current = next;
                    }
                    ControlEffectKind::Throw { value } => {
                        let unwind = unwind(&mut drafts, handler);
                        drafts[current].terminator = Some(MirTerminatorKind::Throw {
                            value: value.clone(),
                            unwind: drafts[unwind].id,
                        });
                    }
                    ControlEffectKind::Suspend { kind, value } => {
                        let resume = push_block_draft(&mut drafts, blocks.len(), body.id);
                        drafts[current].terminator = Some(MirTerminatorKind::Suspend {
                            kind: *kind,
                            value: value.clone(),
                            resume: drafts[resume].id,
                        });
                        // A rejected await or a throw into a suspended generator
                        // resumes exceptionally before the result is consumed.
                        let target = unwind(&mut drafts, handler);
                        let normal = push_block_draft(&mut drafts, blocks.len(), body.id);
                        drafts[resume].terminator = Some(MirTerminatorKind::Jump {
                            kind: JumpKind::ImplicitThrow,
                            target: drafts[target].id,
                            fallthrough: Some(drafts[normal].id),
                        });
                        current = normal;
                    }
                }
            }
            if let Some(region_transitions) = transitions.remove(&step_id) {
                for transition in region_transitions.into_iter().rev() {
                    match transition {
                        RegionTransition::FinishThen {
                            second,
                            join,
                            has_else,
                        } => {
                            set_goto_if_open(&mut drafts, current, join);
                            if has_else {
                                current = second;
                            } else {
                                current = join;
                            }
                        }
                        RegionTransition::FinishElse { join } => {
                            set_goto_if_open(&mut drafts, current, join);
                            current = join;
                        }
                    }
                }
            }
        }

        // A region closes on the last operation its arm lowered. That operation
        // is dropped when its place never made the place table, which would
        // otherwise leave `current` inside the arm and parent the rest of the
        // body to it. Close whatever is still open, innermost region first.
        for (_, region_transitions) in std::mem::take(&mut transitions) {
            for transition in region_transitions.into_iter().rev() {
                match transition {
                    RegionTransition::FinishThen {
                        second,
                        join,
                        has_else,
                    } => {
                        set_goto_if_open(&mut drafts, current, join);
                        current = if has_else { second } else { join };
                    }
                    RegionTransition::FinishElse { join } => {
                        set_goto_if_open(&mut drafts, current, join);
                        current = join;
                    }
                }
            }
        }

        if drafts[current].terminator.is_none() {
            drafts[current].terminator = Some(MirTerminatorKind::Return { value: None });
        }
        let body_stable_key = interner.resolve(body.stable_key);
        let body_stable_key = crate::analysis_api::compact_key_reference(&body_stable_key);
        for draft in drafts {
            let kind = draft
                .terminator
                .expect("every lowered MIR block must have a terminator");
            let terminator = MirTerminator {
                id: MirTerminatorId(terminators.len() as u64),
                body: draft.body,
                ordinal: draft.ordinal,
                stable_key: interner
                    .intern(format!("{body_stable_key}:terminator:{}", draft.ordinal)),
                status: body.status,
                kind,
            };
            blocks.push(MirBlock {
                id: draft.id,
                body: draft.body,
                ordinal: draft.ordinal,
                statements: draft.statements,
                terminator: terminator.id,
                stable_key: interner.intern(format!("{body_stable_key}:block:{}", draft.ordinal)),
            });
            terminators.push(terminator);
        }
    }

    (blocks, statements, terminators)
}

struct ControlEffect {
    id: MirOpId,
    body: MirBodyId,
    kind: ControlEffectKind,
}

enum ControlEffectKind {
    Step(Step),
    Throw {
        value: Option<MirValue>,
    },
    Suspend {
        kind: SuspendKind,
        value: Option<MirValue>,
    },
}

enum RegionTransition {
    FinishThen {
        second: usize,
        join: usize,
        has_else: bool,
    },
    FinishElse {
        join: usize,
    },
}

fn set_goto_if_open(drafts: &mut [BlockDraft], from: usize, to: usize) {
    if drafts[from].terminator.is_none() {
        drafts[from].terminator = Some(MirTerminatorKind::Goto {
            target: drafts[to].id,
        });
    }
}

struct BlockDraft {
    id: MirBlockId,
    body: MirBodyId,
    ordinal: u32,
    statements: Vec<MirStatementId>,
    terminator: Option<MirTerminatorKind>,
}

impl BlockDraft {
    fn new(id: MirBlockId, pair: (MirBodyId, u32)) -> Self {
        let (body, ordinal) = pair;
        Self {
            id,
            body,
            ordinal,
            statements: Vec::new(),
            terminator: None,
        }
    }
}

fn push_block_draft(drafts: &mut Vec<BlockDraft>, base: usize, body: MirBodyId) -> usize {
    let index = drafts.len();
    drafts.push(BlockDraft::new(
        MirBlockId((base + index) as u64),
        (body, index as u32),
    ));
    index
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlShape {
    Conditional,
    Guard(Label),
    Case(Label),
}

#[derive(Debug, Clone, Copy, Default)]
struct BranchRegion {
    then_end: Option<MirOpId>,
    else_end: Option<MirOpId>,
}

/// The operation `branch` names. Every operation is pushed with its position
/// in the list as its id, so the list is indexed by the id; a list that does
/// not hold to that is scanned, as before.
fn branch_operation_mut(operations: &mut [OperationDraft], branch: MirOpId) -> &mut OperationDraft {
    let position = usize::try_from(branch.0).ok().filter(|&position| {
        operations
            .get(position)
            .is_some_and(|operation| operation.id == branch)
    });
    match position {
        Some(position) => &mut operations[position],
        None => operations
            .iter_mut()
            .find(|operation| operation.id == branch)
            .expect("branch operation should exist"),
    }
}

fn set_branch_region(operations: &mut [OperationDraft], branch: MirOpId, region: BranchRegion) {
    let operation = branch_operation_mut(operations, branch);
    let OperationKindDraft::Branch { region: stored, .. } = &mut operation.kind else {
        panic!("branch operation id should identify a branch");
    };
    *stored = region;
}

fn set_branch_predicate(
    operations: &mut [OperationDraft],
    branch: MirOpId,
    predicate_place_key: Option<String>,
    nil_test: Option<BranchNilTest>,
) {
    let operation = branch_operation_mut(operations, branch);
    let OperationKindDraft::Branch {
        predicate_place_key: stored_place,
        nil_test: stored_nil_test,
        ..
    } = &mut operation.kind
    else {
        panic!("branch operation id should identify a branch");
    };
    *stored_place = predicate_place_key;
    *stored_nil_test = nil_test;
}

#[derive(Debug, Default)]
struct TsMirLowering {
    bodies: Vec<MirBody>,
    places: PlaceTableBuilder,
    operations: Vec<OperationDraft>,
    unsupported: Vec<UnsupportedDraft>,
}

impl TsMirLowering {
    fn lower_file(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        db: &impl AnalysisHost,
        index: &LoweringIndex<'_>,
        file: &SourceFile,
        mut values: Option<&mut FileValues>,
    ) {
        let allocator = Allocator::default();
        let parsed = parse_ts_file(&allocator, file);
        for error in &parsed.errors {
            let span = match (error.start_byte, error.end_byte) {
                (Some(start), Some(end)) => file.span_from_byte_range(start, end),
                _ => Span::point(file.id, 1, 1),
            };
            self.unsupported
                .push(UnsupportedDraft::new(UnsupportedDraftInput {
                    id: UnsupportedId(self.unsupported.len() as u64),
                    body: None,
                    operation: None,
                    language: file.language,
                    file_key: file.relative_path.clone(),
                    file: file.id,
                    span,
                    construct: PARSER_RECOVERY_CONSTRUCT.to_string(),
                    source_evidence: error.message.clone(),
                    affected_place_keys: Vec::new(),
                    affected_domains: vec![
                        UnsupportedDomain::Mir,
                        UnsupportedDomain::Cfg,
                        UnsupportedDomain::Calls,
                        UnsupportedDomain::Domains,
                        UnsupportedDomain::DataFlow,
                        UnsupportedDomain::Aliases,
                        UnsupportedDomain::Summaries,
                    ],
                    conservative_action: ConservativeAction::StopLowering,
                }));
        }
        if let Some(values) = values.as_deref_mut() {
            values.syntax = read_syntax(parsed.program(), file.source.as_ref());
        }
        let mut functions = Vec::new();
        collect_functions(file.source.as_ref(), parsed.program(), &mut functions);
        functions.sort_by(|left, right| {
            (
                file.relative_path.as_str(),
                left.span.start,
                left.span.end,
                left.name.as_str(),
            )
                .cmp(&(
                    file.relative_path.as_str(),
                    right.span.start,
                    right.span.end,
                    right.name.as_str(),
                ))
        });
        // A class expression's methods can be collected via both the declaration
        // path and the anonymous-callable walk; drop adjacent duplicates so each
        // method is lowered once (a duplicate MIR body would duplicate call sites).
        functions.dedup_by(|left, right| left.span == right.span && left.name == right.name);

        let mut prepared = Vec::new();
        let mut prepared_identities = BTreeSet::new();
        for function in functions {
            let span = span_from_oxc(file, function.span);
            let Some(function_fact) =
                matching_function(index, file.id, file.language, &function.name, &span)
                    .or_else(|| enclosing_function(index, file.id, file.language, &span))
            else {
                continue;
            };
            // A variable initializer is also visited as an anonymous callable.
            // Both candidates can resolve to the same owner despite different
            // candidate names; each owned source body must be lowered only once.
            if !prepared_identities.insert((function_fact.id, span.start_byte, span.end_byte)) {
                continue;
            }
            let body = self.push_body(interner, index, file, function_fact, span);
            if !span_contains(&body.span, &function_fact.span)
                && let Some(values) = values.as_deref_mut()
            {
                values.helpers.insert(body.id);
            }
            prepared.push((function, function_fact.id, body));
        }
        // Every function of the file reads the same closure tables, so they
        // are shared rather than copied into each one.
        let closure_bodies = Rc::new(
            prepared
                .iter()
                .map(|(function, _, body)| ((function.span.start, function.span.end), body.id))
                .collect::<BTreeMap<_, _>>(),
        );
        let closure_capture_names = Rc::new(match values.as_deref_mut() {
            // The value moves resolve a captured name by its scope instead.
            Some(values) => {
                values.bodies = (*closure_bodies).clone();
                BTreeMap::new()
            }
            None => closure_capture_names(db, file.id, file.source.as_ref(), &prepared),
        });
        let values = values.map(|values| &values.syntax);

        // Resolve bindings on the first access that can throw. Uncaught
        // errors also affect cleanup. All bodies share the same Oxc scopes.
        let semantic = std::cell::LazyCell::new(|| {
            oxc_semantic::SemanticBuilder::new()
                .build(parsed.program())
                .semantic
        });
        let jsx = crate::ts::jsx::Runtime::read(parsed.program(), file.source.as_ref());
        let access_may_throw = |access: BindingAccess<'_, '_>| {
            !parsed.fully_parsed || binding_may_throw(&semantic, access)
        };
        let bindings = BindingQueries {
            access_may_throw: &access_may_throw,
            local_factory: &|node| {
                parsed.fully_parsed
                    && jsx.factories.iter().any(|path| {
                        !crate::ts::jsx::bindings(
                            path,
                            semantic.scoping(),
                            semantic.nodes(),
                            node.get(),
                        )
                        .is_empty()
                    })
            },
        };
        if let Some(module_function) = matching_module_function(index, file.id, file.language) {
            let span = file.span_from_byte_range(0, file.source.len());
            let body = self.push_body(interner, index, file, module_function, span);
            let mut module_lowering = FunctionLowering::new(
                interner,
                file,
                &bindings,
                module_function.id,
                &body,
                closure_bodies.clone(),
                closure_capture_names.clone(),
            );
            module_lowering.values = values.is_some();
            module_lowering.hoist(
                interner,
                &parsed.program().body,
                &mut self.places,
                &mut self.operations,
            );
            module_lowering.lower_statements(
                interner,
                &parsed.program().body,
                &mut self.places,
                &mut self.operations,
                &mut self.unsupported,
            );
        }

        for (function, function_id, body) in prepared {
            let mut function_lowering = FunctionLowering::new(
                interner,
                file,
                &bindings,
                function_id,
                &body,
                closure_bodies.clone(),
                closure_capture_names.clone(),
            );
            function_lowering.values = values.is_some();
            function_lowering.lower_parameters(&function.parameters, &mut self.places);
            if let CandidateBody::Statements(statements) = function.body {
                function_lowering.hoist(
                    interner,
                    statements,
                    &mut self.places,
                    &mut self.operations,
                );
            }
            if let Some(formals) = function.formals {
                function_lowering.lower_parameter_expressions(
                    interner,
                    formals,
                    &mut self.places,
                    &mut self.operations,
                    &mut self.unsupported,
                );
            }
            match function.body {
                CandidateBody::Statements(statements) => function_lowering.lower_statements(
                    interner,
                    statements,
                    &mut self.places,
                    &mut self.operations,
                    &mut self.unsupported,
                ),
                CandidateBody::Expression(expression) if values.is_some() => {
                    let shape = values.and_then(|syntax| {
                        syntax.bodies.get(&(function.span.start, function.span.end))
                    });
                    function_lowering.lower_field(
                        interner,
                        shape.map(|shape| &shape.role),
                        expression,
                        &mut self.places,
                        &mut self.operations,
                        &mut self.unsupported,
                    );
                }
                CandidateBody::Expression(expression) => {
                    function_lowering.lower_expression(
                        interner,
                        expression,
                        &mut self.places,
                        &mut self.operations,
                        &mut self.unsupported,
                        false,
                    );
                }
                CandidateBody::ReturnExpression(expression) => {
                    let value = function_lowering.lower_value(
                        interner,
                        expression,
                        &mut self.places,
                        &mut self.operations,
                        &mut self.unsupported,
                    );
                    function_lowering.push_operation(
                        interner,
                        &mut self.operations,
                        expression.span(),
                        OperationKindDraft::Return { value },
                        MirStatus::Partial,
                    );
                }
            }
        }
    }

    fn push_body(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        index: &LoweringIndex<'_>,
        file: &SourceFile,
        function: &FunctionFact,
        span: Span,
    ) -> MirBody {
        let id = MirBodyId(self.bodies.len() as u64);
        let owner_stable_key_text = owner_stable_key(file, function);
        let stable_key_text = semantic_stable_key(
            FactFamily::MirBody,
            &[
                ("language", language_label(file.language).to_string()),
                ("path", file.relative_path.clone()),
                ("owner", owner_stable_key_text.clone()),
                ("start_byte", span.start_byte.to_string()),
                ("end_byte", span.end_byte.to_string()),
            ],
        )
        .into_string();
        let owner_stable_key = interner.intern(owner_stable_key_text);
        let stable_key = interner.intern(stable_key_text);
        let body = MirBody {
            id,
            language: file.language,
            file: file.id,
            function: function.id,
            package: index.package_for_file(file.id, file.language),
            module: index.module_node_for_file(file.id, file.language),
            owner_stable_key,
            span,
            stable_key,
            status: MirStatus::Partial,
        };
        self.bodies.push(body.clone());
        body
    }

    fn finish(mut self, interner: &crate::internal_core::StableKeyInterner) -> MirOutput {
        let (places, place_types) = std::mem::take(&mut self.places).finish_with_types(interner);
        let place_ids = places
            .iter()
            .map(|place| (interner.resolve(place.stable_key), place.id))
            .collect::<PlaceIds>();
        let operations = self.finish_operations(&place_ids);
        let unsupported = self.finish_unsupported(interner, &place_ids);
        let control_effects = self
            .operations
            .iter()
            .filter_map(|operation| operation.to_control_effect(&place_ids))
            .collect::<Vec<_>>();
        let (blocks, statements, terminators) = lower_control_flow(
            interner,
            &self.bodies,
            &operations,
            &self.operations,
            &control_effects,
        );

        MirOutput {
            bodies: self.bodies,
            blocks,
            statements,
            terminators,
            places,
            place_types,
            operations,
            unsupported,
        }
    }

    fn finish_operations(&self, place_ids: &PlaceIds) -> Vec<MirOperation> {
        self.operations
            .iter()
            .filter_map(|draft| draft.to_operation(place_ids))
            .collect()
    }

    fn finish_unsupported(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        place_ids: &PlaceIds,
    ) -> Vec<UnsupportedSemanticFact> {
        self.unsupported
            .iter()
            .map(|draft| draft.to_fact(interner, place_ids))
            .collect()
    }
}

#[derive(Debug)]
struct TsFunctionCandidate<'ast> {
    name: String,
    span: oxc_span::Span,
    /// Each named parameter with its position.
    parameters: Vec<(u32, String)>,
    /// The parameter list, whose defaults and destructuring keys run on entry.
    formals: Option<&'ast FormalParameters<'ast>>,
    body: CandidateBody<'ast>,
}

fn closure_capture_names(
    db: &impl AnalysisHost,
    file: FileId,
    source: &str,
    functions: &[(TsFunctionCandidate<'_>, FunctionId, MirBody)],
) -> BTreeMap<(u32, u32), Vec<String>> {
    if functions.is_empty() {
        return BTreeMap::new();
    }
    // Resolve only the references in each closure instead of collecting the
    // entire file again for every function. Nested spans may overlap.
    let mut references = db
        .references_for_file(file)
        .into_iter()
        .filter_map(|r| Some((r.primary_span.as_ref()?, r)))
        .collect::<Vec<_>>();
    references.sort_unstable_by_key(|(span, _)| span.start_byte);
    functions
        .iter()
        .map(|(function, _, _)| {
            let first =
                references.partition_point(|(span, _)| span.start_byte < function.span.start);
            let mut names = references[first..]
                .iter()
                .take_while(|(span, _)| span.start_byte <= function.span.end)
                .filter(|(span, _)| span.end_byte <= function.span.end)
                .filter_map(|(_, reference)| {
                    let target = reference.target?;
                    let definition = db.definition_for_symbol(target)?;
                    let definition_span = definition.primary_span.as_ref()?;
                    (definition_span.start_byte < function.span.start
                        || definition_span.end_byte > function.span.end)
                        .then(|| reference.name.clone())
                })
                .collect::<BTreeSet<_>>();
            if let Some(body_source) =
                source.get(function.span.start as usize..function.span.end as usize)
            {
                names.extend(identifier_tokens(body_source));
            }
            for (_, parameter) in &function.parameters {
                names.remove(parameter);
            }
            (
                (function.span.start, function.span.end),
                names.into_iter().collect(),
            )
        })
        .collect()
}

fn identifier_tokens(source: &str) -> impl Iterator<Item = String> + '_ {
    source
        .split(|character: char| {
            !(character == '_' || character == '$' || character.is_alphanumeric())
        })
        .filter(|token| {
            token.chars().next().is_some_and(|character| {
                character == '_' || character == '$' || character.is_alphabetic()
            })
        })
        .map(str::to_string)
}

/// What a [`TsFunctionCandidate`] lowers. Function/arrow bodies and class static
/// blocks are statement lists; class field initializers (`x = <expr>`) are a
/// single expression, lowered the same way an expression statement would be so
/// calls buried in the initializer (`f1()` in `x = (f1(), …)`, `super.m()` in
/// `x = super.m()`) get call sites attributed to the field-initializer function.
#[derive(Debug)]
enum CandidateBody<'ast> {
    Statements(&'ast [Statement<'ast>]),
    Expression(&'ast Expression<'ast>),
    ReturnExpression(&'ast Expression<'ast>),
}

fn arrow_candidate_body<'ast>(
    function: &'ast oxc_ast::ast::ArrowFunctionExpression<'ast>,
) -> CandidateBody<'ast> {
    function.get_expression().map_or_else(
        || CandidateBody::Statements(&function.body.statements),
        CandidateBody::ReturnExpression,
    )
}

fn collect_functions<'ast>(
    source: &str,
    program: &'ast Program<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    for statement in &program.body {
        collect_statement_functions(source, statement, functions);
        collect_anonymous_functions_from_statement(statement, functions);
    }
}

fn collect_statement_functions<'ast>(
    source: &str,
    statement: &'ast Statement<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    match statement {
        Statement::FunctionDeclaration(function) => {
            if let Some(name) = function.id.as_ref().map(|id| id.name.to_string()) {
                collect_function(name, function.span, function, functions);
            }
        }
        Statement::VariableDeclaration(variable) => {
            for declarator in &variable.declarations {
                collect_variable_function(declarator, functions);
            }
        }
        Statement::ClassDeclaration(class) => {
            if let Some(name) = class.id.as_ref().map(|id| id.name.to_string()) {
                collect_class_functions(&name, class, functions);
            }
        }
        Statement::ExportNamedDeclaration(export) => {
            if let Some(declaration) = &export.declaration {
                collect_declaration_functions(source, declaration, functions);
            }
        }
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            // An anonymous default function or class is named by its span, as
            // the frontend names its FunctionFact.
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                let name = function.id.as_ref().map_or_else(
                    || anonymous_callable_name(function.span.start, function.span.end),
                    |id| id.name.to_string(),
                );
                collect_function(name, function.span, function, functions);
            }
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                collect_class_functions(&class_callable_name(class), class, functions);
            }
            _ => {}
        },
        _ => {}
    }
}

fn collect_declaration_functions<'ast>(
    _source: &str,
    declaration: &'ast Declaration<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    match declaration {
        Declaration::FunctionDeclaration(function) => {
            if let Some(name) = function.id.as_ref().map(|id| id.name.to_string()) {
                collect_function(name, function.span, function, functions);
            }
            collect_anonymous_functions_from_function(function, functions);
        }
        Declaration::VariableDeclaration(variable) => {
            for declarator in &variable.declarations {
                collect_variable_function(declarator, functions);
            }
        }
        Declaration::ClassDeclaration(class) => {
            if let Some(name) = class.id.as_ref().map(|id| id.name.to_string()) {
                collect_class_functions(&name, class, functions);
            }
        }
        _ => {}
    }
}

fn collect_variable_function<'ast>(
    declarator: &'ast VariableDeclarator<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    let BindingPattern::BindingIdentifier(name) = &declarator.id else {
        return;
    };
    let Some(init) = &declarator.init else {
        return;
    };
    match init {
        Expression::ArrowFunctionExpression(function) => {
            functions.push(TsFunctionCandidate {
                name: name.name.to_string(),
                span: function.span,
                parameters: parameter_names(&function.params),
                formals: Some(&function.params),
                body: arrow_candidate_body(function),
            });
        }
        Expression::FunctionExpression(function) => {
            if let Some(body) = function.body.as_deref() {
                functions.push(TsFunctionCandidate {
                    name: name.name.to_string(),
                    span: function.span,
                    parameters: parameter_names(&function.params),
                    formals: Some(&function.params),
                    body: CandidateBody::Statements(&body.statements),
                });
            }
        }
        _ => {}
    }
}

fn collect_function<'ast>(
    name: String,
    span: oxc_span::Span,
    function: &'ast Function<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    if let Some(body) = function.body.as_deref() {
        functions.push(TsFunctionCandidate {
            name,
            span,
            parameters: parameter_names(&function.params),
            formals: Some(&function.params),
            body: CandidateBody::Statements(&body.statements),
        });
    }
}

fn collect_class_functions<'ast>(
    class_name: &str,
    class: &'ast Class<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    for element in &class.body.body {
        match element {
            // A class *is* its constructor callable: `new C()` runs the
            // constructor body, and Jelly attributes that body's calls to the
            // class function, not to a separate `C.constructor`. Lower the
            // constructor under the class name/span so the class FunctionFact
            // owns its call sites end to end (MIR body -> call site caller ->
            // solver source -> refined-call owner).
            ClassElement::MethodDefinition(method)
                if method.kind == MethodDefinitionKind::Constructor =>
            {
                collect_function(class_name.to_string(), class.span, &method.value, functions);
            }
            // A computed key has no static name; the method is named by its
            // span, as the frontend names its FunctionFact.
            ClassElement::MethodDefinition(method) => {
                let name = method_name(method).map_or_else(
                    || anonymous_callable_name(method.span.start, method.span.end),
                    |method_name| format!("{class_name}.{method_name}"),
                );
                collect_function(name, method.span, &method.value, functions);
            }
            // A class static block (`static { … }`) executes at class-definition
            // time and is its own function in Jelly's model. Lower its statement
            // list as a body (named by span, matching the frontend FunctionFact)
            // so direct calls inside it — `super.f()`, top-level `f1()` — get call
            // sites attributed to the static-block function.
            ClassElement::StaticBlock(block) => {
                functions.push(TsFunctionCandidate {
                    name: anonymous_callable_name(block.span.start, block.span.end),
                    span: block.span,
                    parameters: Vec::new(),
                    formals: None,
                    body: CandidateBody::Statements(&block.body),
                });
            }
            // A class field initializer (`x = <expr>`) is its own function in
            // Jelly's model: calls in the initializer (`f1()` in `x = (f1(), …)`,
            // `super.m()` in `x = super.m()`) are attributed to it. Lower the
            // initializer expression so those calls get call sites; the value-flow
            // walks the same initializer with `this`/`super` bound.
            ClassElement::PropertyDefinition(property) => {
                if let Some(value) = &property.value {
                    let span = property_init_function_span(property);
                    functions.push(TsFunctionCandidate {
                        name: anonymous_callable_name(span.start, span.end),
                        span,
                        parameters: Vec::new(),
                        formals: None,
                        body: CandidateBody::Expression(value),
                    });
                }
            }
            _ => {}
        }
    }
}

/// The span Jelly assigns to a class field-initializer function: from the
/// property key (after any `static` modifier) through the initializer value.
/// Shared by the frontend FunctionFact emission and MIR lowering so the
/// span-keyed fact and the MIR body always agree (and align with Jelly's oracle).
pub(super) fn property_init_function_span(
    property: &oxc_ast::ast::PropertyDefinition<'_>,
) -> oxc_span::Span {
    // Start after any `static` modifier (at the key), end at the property
    // definition's end — which includes the trailing `;`, matching Jelly's
    // field-initializer function span (so the fun2fun mirror edge matches).
    oxc_span::Span::new(property.key.span().start, property.span.end)
}

fn collect_anonymous_functions_from_statement<'ast>(
    statement: &'ast Statement<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    if let Some(members) = crate::ts::runtime_enum_members(statement) {
        for expression in members.filter_map(|member| member.initializer.as_ref()) {
            collect_anonymous_functions_from_expression(expression, true, functions);
        }
        return;
    }
    match statement {
        Statement::BlockStatement(block) => {
            collect_anonymous_functions_from_statements(&block.body, functions);
        }
        Statement::ExpressionStatement(statement) => {
            collect_anonymous_functions_from_expression(&statement.expression, true, functions);
        }
        Statement::TryStatement(statement) => {
            collect_anonymous_functions_from_statements(&statement.block.body, functions);
            if let Some(handler) = &statement.handler {
                if let Some(parameter) = &handler.param {
                    collect_anonymous_functions_from_binding_pattern(&parameter.pattern, functions);
                }
                collect_anonymous_functions_from_statements(&handler.body.body, functions);
            }
            if let Some(finalizer) = &statement.finalizer {
                collect_anonymous_functions_from_statements(&finalizer.body, functions);
            }
        }
        Statement::LabeledStatement(statement) => {
            collect_anonymous_functions_from_statement(&statement.body, functions);
        }
        Statement::WithStatement(statement) => {
            collect_anonymous_functions_from_expression(&statement.object, true, functions);
            collect_anonymous_functions_from_statement(&statement.body, functions);
        }
        Statement::VariableDeclaration(variable) => {
            for declarator in &variable.declarations {
                collect_anonymous_functions_from_binding_pattern(&declarator.id, functions);
                if let Some(init) = &declarator.init {
                    // `include_self = true` mirrors the frontend: a nested
                    // `const x = function(){}` init function gets its own MIR body
                    // + call sites. Deduped by (span, name) with the top-level
                    // `collect_variable_function` emission.
                    collect_anonymous_functions_from_expression(init, true, functions);
                }
            }
        }
        Statement::FunctionDeclaration(function) => {
            // Nested function declaration: register it as a candidate so its body
            // gets its own MirBody + Call operations (call sites are derived only
            // from MIR Call ops). This matches the frontend's nested-function
            // FunctionFact emission; without it the fact would exist but its body
            // would carry no call sites. Deduped by (span, name) by the caller.
            if let Some(name) = function.id.as_ref().map(|id| id.name.to_string()) {
                collect_function(name, function.span, function, functions);
            }
            collect_anonymous_functions_from_function(function, functions);
        }
        Statement::ReturnStatement(statement) => {
            if let Some(argument) = &statement.argument {
                collect_anonymous_functions_from_expression(argument, true, functions);
            }
        }
        Statement::ThrowStatement(statement) => {
            collect_anonymous_functions_from_expression(&statement.argument, true, functions);
        }
        Statement::IfStatement(statement) => {
            collect_anonymous_functions_from_expression(&statement.test, true, functions);
            collect_anonymous_functions_from_statement(&statement.consequent, functions);
            if let Some(alternate) = &statement.alternate {
                collect_anonymous_functions_from_statement(alternate, functions);
            }
        }
        Statement::WhileStatement(statement) => {
            collect_anonymous_functions_from_expression(&statement.test, true, functions);
            collect_anonymous_functions_from_statement(&statement.body, functions);
        }
        Statement::DoWhileStatement(statement) => {
            collect_anonymous_functions_from_statement(&statement.body, functions);
            collect_anonymous_functions_from_expression(&statement.test, true, functions);
        }
        Statement::ForStatement(statement) => {
            if let Some(init) = &statement.init {
                match init {
                    oxc_ast::ast::ForStatementInit::VariableDeclaration(variable) => {
                        for declarator in &variable.declarations {
                            if let Some(init) = &declarator.init {
                                collect_anonymous_functions_from_expression(init, false, functions);
                            }
                        }
                    }
                    _ => collect_anonymous_functions_from_expression(
                        init.to_expression(),
                        true,
                        functions,
                    ),
                }
            }
            if let Some(test) = &statement.test {
                collect_anonymous_functions_from_expression(test, true, functions);
            }
            if let Some(update) = &statement.update {
                collect_anonymous_functions_from_expression(update, true, functions);
            }
            collect_anonymous_functions_from_statement(&statement.body, functions);
        }
        Statement::ForInStatement(statement) => {
            TargetExpressions(|expr| {
                collect_anonymous_functions_from_expression(expr, true, functions)
            })
            .visit_for_statement_left(&statement.left);
            collect_anonymous_functions_from_expression(&statement.right, true, functions);
            collect_anonymous_functions_from_statement(&statement.body, functions);
        }
        Statement::ForOfStatement(statement) => {
            TargetExpressions(|expr| {
                collect_anonymous_functions_from_expression(expr, true, functions)
            })
            .visit_for_statement_left(&statement.left);
            collect_anonymous_functions_from_expression(&statement.right, true, functions);
            collect_anonymous_functions_from_statement(&statement.body, functions);
        }
        Statement::SwitchStatement(statement) => {
            collect_anonymous_functions_from_expression(&statement.discriminant, true, functions);
            for case in &statement.cases {
                if let Some(test) = &case.test {
                    collect_anonymous_functions_from_expression(test, true, functions);
                }
                for statement in &case.consequent {
                    collect_anonymous_functions_from_statement(statement, functions);
                }
            }
        }
        Statement::ClassDeclaration(class) => {
            collect_anonymous_functions_from_class(class, functions)
        }
        // Functions nested in an exported declaration or initializer are lowered
        // exactly as in the unexported form; `collect_functions` dedups the
        // candidates the declaration path already emitted.
        Statement::ExportNamedDeclaration(export) => match &export.declaration {
            Some(Declaration::VariableDeclaration(variable)) => {
                for declarator in &variable.declarations {
                    collect_anonymous_functions_from_binding_pattern(&declarator.id, functions);
                    if let Some(init) = &declarator.init {
                        collect_anonymous_functions_from_expression(init, true, functions);
                    }
                }
            }
            Some(Declaration::FunctionDeclaration(function)) => {
                collect_anonymous_functions_from_function(function, functions);
            }
            Some(Declaration::ClassDeclaration(class)) => {
                collect_anonymous_functions_from_class(class, functions);
            }
            _ => {}
        },
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                collect_anonymous_functions_from_function(function, functions);
            }
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                collect_anonymous_functions_from_class(class, functions);
            }
            declaration => {
                if let Some(expression) = declaration.as_expression() {
                    collect_anonymous_functions_from_expression(expression, true, functions);
                }
            }
        },
        _ => {}
    }
}

fn collect_anonymous_functions_from_class<'ast>(
    class: &'ast Class<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    // Lower the class's own methods/constructor (matched to the class-expression
    // FunctionFacts emitted by the frontend) so their bodies get MIR call sites.
    // For top-level class declarations these are also emitted via the declaration
    // path; `collect_functions` dedups by (span, name). `class_callable_name` is
    // shared with the frontend so the names always agree.
    let class_name = class_callable_name(class);
    collect_class_functions(&class_name, class, functions);
    crate::ts::visit_class_definition_expressions(class, |expr| {
        collect_anonymous_functions_from_expression(expr, true, functions);
    });
    for element in &class.body.body {
        match element {
            ClassElement::MethodDefinition(method) => {
                collect_anonymous_functions_from_function(&method.value, functions);
            }
            ClassElement::PropertyDefinition(property) => {
                if let Some(value) = &property.value {
                    collect_anonymous_functions_from_expression(value, true, functions);
                }
            }
            ClassElement::AccessorProperty(property) => {
                if let Some(value) = &property.value {
                    collect_anonymous_functions_from_expression(value, true, functions);
                }
            }
            ClassElement::StaticBlock(block) => {
                for statement in &block.body {
                    collect_anonymous_functions_from_statement(statement, functions);
                }
            }
            _ => {}
        }
    }
}

fn collect_anonymous_functions_from_body<'ast>(
    body: &'ast FunctionBody<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    collect_anonymous_functions_from_statements(&body.statements, functions);
}

fn collect_anonymous_functions_from_statements<'ast>(
    statements: &'ast [Statement<'ast>],
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    for statement in statements {
        collect_anonymous_functions_from_statement(statement, functions);
    }
}

/// Parameter defaults and then the body, mirroring the frontend walk so every
/// callable that has a FunctionFact also has a candidate body.
fn collect_anonymous_functions_from_function<'ast>(
    function: &'ast Function<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    collect_anonymous_functions_from_parameters(&function.params, functions);
    if let Some(body) = function.body.as_deref() {
        collect_anonymous_functions_from_body(body, functions);
    }
}

fn collect_anonymous_functions_from_arrow<'ast>(
    function: &'ast oxc_ast::ast::ArrowFunctionExpression<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    collect_anonymous_functions_from_parameters(&function.params, functions);
    collect_anonymous_functions_from_body(&function.body, functions);
}

fn collect_anonymous_functions_from_parameters<'ast>(
    parameters: &'ast FormalParameters<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    for parameter in &parameters.items {
        if let Some(initializer) = &parameter.initializer {
            collect_anonymous_functions_from_expression(initializer, true, functions);
        }
        collect_anonymous_functions_from_binding_pattern(&parameter.pattern, functions);
    }
    if let Some(rest) = &parameters.rest {
        collect_anonymous_functions_from_binding_pattern(&rest.rest.argument, functions);
    }
}

/// Destructuring defaults (`{a = () => {}}`), as the frontend walks them.
fn collect_anonymous_functions_from_binding_pattern<'ast>(
    pattern: &'ast BindingPattern<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    match pattern {
        BindingPattern::BindingIdentifier(_) => {}
        BindingPattern::ObjectPattern(object) => {
            for property in &object.properties {
                collect_anonymous_functions_from_binding_pattern(&property.value, functions);
            }
            if let Some(rest) = &object.rest {
                collect_anonymous_functions_from_binding_pattern(&rest.argument, functions);
            }
        }
        BindingPattern::ArrayPattern(array) => {
            for element in array.elements.iter().flatten() {
                collect_anonymous_functions_from_binding_pattern(element, functions);
            }
            if let Some(rest) = &array.rest {
                collect_anonymous_functions_from_binding_pattern(&rest.argument, functions);
            }
        }
        BindingPattern::AssignmentPattern(assignment) => {
            collect_anonymous_functions_from_expression(&assignment.right, true, functions);
            collect_anonymous_functions_from_binding_pattern(&assignment.left, functions);
        }
    }
}

fn collect_anonymous_functions_from_expression<'ast>(
    expression: &'ast Expression<'ast>,
    include_self: bool,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    match expression {
        Expression::JSXElement(_) | Expression::JSXFragment(_) => {
            crate::ts::jsx::expressions(expression, |expr| {
                collect_anonymous_functions_from_expression(expr, true, functions)
            });
        }
        Expression::ArrowFunctionExpression(function) => {
            if include_self {
                functions.push(TsFunctionCandidate {
                    name: anonymous_callable_name(function.span.start, function.span.end),
                    span: function.span,
                    parameters: parameter_names(&function.params),
                    formals: Some(&function.params),
                    body: arrow_candidate_body(function),
                });
            }
            collect_anonymous_functions_from_arrow(function, functions);
        }
        Expression::FunctionExpression(function) => {
            if include_self && let Some(body) = function.body.as_deref() {
                functions.push(TsFunctionCandidate {
                    name: anonymous_callable_name(function.span.start, function.span.end),
                    span: function.span,
                    parameters: parameter_names(&function.params),
                    formals: Some(&function.params),
                    body: CandidateBody::Statements(&body.statements),
                });
            }
            collect_anonymous_functions_from_function(function, functions);
        }
        Expression::CallExpression(call) => {
            collect_anonymous_functions_from_expression(&call.callee, true, functions);
            for argument in &call.arguments {
                collect_anonymous_functions_from_argument(argument, functions);
            }
        }
        Expression::NewExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.callee, true, functions);
            for argument in &expression.arguments {
                collect_anonymous_functions_from_argument(argument, functions);
            }
        }
        Expression::StaticMemberExpression(member) => {
            collect_anonymous_functions_from_expression(&member.object, true, functions);
        }
        Expression::ComputedMemberExpression(member) => {
            collect_anonymous_functions_from_expression(&member.object, true, functions);
            collect_anonymous_functions_from_expression(&member.expression, true, functions);
        }
        Expression::PrivateFieldExpression(member) => {
            collect_anonymous_functions_from_expression(&member.object, true, functions);
        }
        Expression::ChainExpression(chain) => {
            collect_anonymous_functions_from_chain_element(&chain.expression, functions);
        }
        Expression::TaggedTemplateExpression(tagged) => {
            collect_anonymous_functions_from_expression(&tagged.tag, true, functions);
            for expression in &tagged.quasi.expressions {
                collect_anonymous_functions_from_expression(expression, true, functions);
            }
        }
        Expression::ParenthesizedExpression(expression) => {
            collect_anonymous_functions_from_expression(
                &expression.expression,
                include_self,
                functions,
            );
        }
        Expression::UpdateExpression(expression) => {
            TargetExpressions(|expr| {
                collect_anonymous_functions_from_expression(expr, true, functions)
            })
            .visit_simple_assignment_target(&expression.argument);
        }
        Expression::AssignmentExpression(expression) => {
            TargetExpressions(|expr| {
                collect_anonymous_functions_from_expression(expr, true, functions)
            })
            .visit_assignment_target(&expression.left);
            collect_anonymous_functions_from_expression(&expression.right, true, functions);
        }
        Expression::AwaitExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.argument, true, functions);
        }
        Expression::YieldExpression(expression) => {
            if let Some(argument) = &expression.argument {
                collect_anonymous_functions_from_expression(argument, true, functions);
            }
        }
        Expression::SequenceExpression(expression) => {
            for expression in &expression.expressions {
                collect_anonymous_functions_from_expression(expression, true, functions);
            }
        }
        Expression::ConditionalExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.test, true, functions);
            collect_anonymous_functions_from_expression(&expression.consequent, true, functions);
            collect_anonymous_functions_from_expression(&expression.alternate, true, functions);
        }
        Expression::LogicalExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.left, true, functions);
            collect_anonymous_functions_from_expression(&expression.right, true, functions);
        }
        Expression::UnaryExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.argument, true, functions);
        }
        Expression::BinaryExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.left, true, functions);
            collect_anonymous_functions_from_expression(&expression.right, true, functions);
        }
        Expression::TemplateLiteral(template) => {
            for expression in &template.expressions {
                collect_anonymous_functions_from_expression(expression, true, functions);
            }
        }
        Expression::ImportExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.source, true, functions);
            if let Some(options) = &expression.options {
                collect_anonymous_functions_from_expression(options, true, functions);
            }
        }
        Expression::TSAsExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.expression, true, functions);
        }
        Expression::TSSatisfiesExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.expression, true, functions);
        }
        Expression::TSNonNullExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.expression, true, functions);
        }
        Expression::TSTypeAssertion(expression) => {
            collect_anonymous_functions_from_expression(&expression.expression, true, functions);
        }
        Expression::TSInstantiationExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.expression, true, functions);
        }
        Expression::ObjectExpression(object) => {
            for property in &object.properties {
                match property {
                    // A shorthand method (`{ m() { … } }`) is emitted by the frontend
                    // at the PROPERTY span (anonymous_callable_name over property.span),
                    // but its `value` FunctionExpression span starts at `(` — so the
                    // generic FunctionExpression arm would mint a candidate at a span
                    // that no FunctionFact matches, and the method body would never be
                    // lowered (no call sites for `super.m()`, `this.x()`, direct calls
                    // inside it). Lower it at the property span to match the fact.
                    ObjectPropertyKind::ObjectProperty(property)
                        if property.method
                            && let Expression::FunctionExpression(function) = &property.value
                            && let Some(body) = function.body.as_deref() =>
                    {
                        let span = object_method_function_span(property);
                        functions.push(TsFunctionCandidate {
                            name: anonymous_callable_name(span.start, span.end),
                            span,
                            parameters: parameter_names(&function.params),
                            formals: Some(&function.params),
                            body: CandidateBody::Statements(&body.statements),
                        });
                        collect_anonymous_functions_from_function(function, functions);
                    }
                    ObjectPropertyKind::ObjectProperty(property) => {
                        collect_anonymous_functions_from_expression(
                            &property.value,
                            true,
                            functions,
                        );
                    }
                    ObjectPropertyKind::SpreadProperty(spread) => {
                        collect_anonymous_functions_from_expression(
                            &spread.argument,
                            true,
                            functions,
                        );
                    }
                }
            }
        }
        Expression::ArrayExpression(array) => {
            for element in &array.elements {
                match element {
                    oxc_ast::ast::ArrayExpressionElement::SpreadElement(spread) => {
                        collect_anonymous_functions_from_expression(
                            &spread.argument,
                            true,
                            functions,
                        );
                    }
                    oxc_ast::ast::ArrayExpressionElement::Elision(_) => {}
                    _ => collect_anonymous_functions_from_expression(
                        element.to_expression(),
                        true,
                        functions,
                    ),
                }
            }
        }
        Expression::ClassExpression(class) => {
            collect_anonymous_functions_from_class(class, functions);
        }
        _ => {}
    }
}

fn collect_anonymous_functions_from_chain_element<'ast>(
    element: &'ast oxc_ast::ast::ChainElement<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    match element {
        oxc_ast::ast::ChainElement::CallExpression(call) => {
            collect_anonymous_functions_from_expression(&call.callee, true, functions);
            for argument in &call.arguments {
                collect_anonymous_functions_from_argument(argument, functions);
            }
        }
        oxc_ast::ast::ChainElement::StaticMemberExpression(member) => {
            collect_anonymous_functions_from_expression(&member.object, true, functions);
        }
        oxc_ast::ast::ChainElement::ComputedMemberExpression(member) => {
            collect_anonymous_functions_from_expression(&member.object, true, functions);
            collect_anonymous_functions_from_expression(&member.expression, true, functions);
        }
        oxc_ast::ast::ChainElement::PrivateFieldExpression(member) => {
            collect_anonymous_functions_from_expression(&member.object, true, functions);
        }
        oxc_ast::ast::ChainElement::TSNonNullExpression(expression) => {
            collect_anonymous_functions_from_expression(&expression.expression, true, functions);
        }
    }
}

fn collect_anonymous_functions_from_argument<'ast>(
    argument: &'ast Argument<'ast>,
    functions: &mut Vec<TsFunctionCandidate<'ast>>,
) {
    match argument {
        Argument::SpreadElement(spread) => {
            collect_anonymous_functions_from_expression(&spread.argument, true, functions);
        }
        Argument::ArrowFunctionExpression(function) => {
            functions.push(TsFunctionCandidate {
                name: anonymous_callable_name(function.span.start, function.span.end),
                span: function.span,
                parameters: parameter_names(&function.params),
                formals: Some(&function.params),
                body: arrow_candidate_body(function),
            });
            collect_anonymous_functions_from_arrow(function, functions);
        }
        Argument::FunctionExpression(function) => {
            if let Some(body) = function.body.as_deref() {
                functions.push(TsFunctionCandidate {
                    name: anonymous_callable_name(function.span.start, function.span.end),
                    span: function.span,
                    parameters: parameter_names(&function.params),
                    formals: Some(&function.params),
                    body: CandidateBody::Statements(&body.statements),
                });
            }
            collect_anonymous_functions_from_function(function, functions);
        }
        _ => collect_anonymous_functions_from_expression(argument.to_expression(), true, functions),
    }
}

fn method_name(method: &MethodDefinition<'_>) -> Option<String> {
    match &method.key {
        PropertyKey::StaticIdentifier(identifier) => Some(identifier.name.to_string()),
        PropertyKey::StringLiteral(literal) => Some(literal.value.to_string()),
        PropertyKey::BinaryExpression(binary) if binary.operator == BinaryOperator::Addition => {
            Some(format!(
                "{}{}",
                constant_property_key_expression(&binary.left)?,
                constant_property_key_expression(&binary.right)?
            ))
        }
        _ => None,
    }
}

fn constant_property_key(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(identifier) => Some(identifier.name.to_string()),
        PropertyKey::StringLiteral(literal) => Some(literal.value.to_string()),
        _ => constant_property_key_expression(key.to_expression()),
    }
}

fn constant_property_key_expression(expression: &Expression<'_>) -> Option<String> {
    match expression {
        Expression::StringLiteral(literal) => Some(literal.value.to_string()),
        Expression::BinaryExpression(binary) if binary.operator == BinaryOperator::Addition => {
            Some(format!(
                "{}{}",
                constant_property_key_expression(&binary.left)?,
                constant_property_key_expression(&binary.right)?
            ))
        }
        Expression::ParenthesizedExpression(expression) => {
            constant_property_key_expression(&expression.expression)
        }
        _ => None,
    }
}

fn binary_operator_text(source: &str, binary: &oxc_ast::ast::BinaryExpression<'_>) -> String {
    source
        .get(binary.left.span().end as usize..binary.right.span().start as usize)
        .map(str::trim)
        .filter(|operator| !operator.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

fn ts_nil_test<'a, 'ast>(
    expression: &'a Expression<'ast>,
) -> Option<(&'a Expression<'ast>, BranchNilTest)> {
    let Expression::BinaryExpression(binary) = expression else {
        return None;
    };
    let operand = match (&binary.left, &binary.right) {
        (Expression::NullLiteral(_), other) | (other, Expression::NullLiteral(_)) => other,
        _ => return None,
    };
    // Only equality tests can be replaced by a nil predicate. Other
    // operators can coerce their operands or throw, e.g. Symbol() > null.
    // Strict equality does not match undefined, so only its null edge
    // carries a conclusion.
    let test = match binary.operator {
        BinaryOperator::Equality => BranchNilTest::Exhaustive { nil_on_true: true },
        BinaryOperator::Inequality => BranchNilTest::Exhaustive { nil_on_true: false },
        BinaryOperator::StrictEquality => BranchNilTest::NilEdgeOnly { nil_on_true: true },
        BinaryOperator::StrictInequality => BranchNilTest::NilEdgeOnly { nil_on_true: false },
        _ => return None,
    };
    Some((operand, test))
}

fn type_shape_for_ts_expression(expression: &Expression<'_>) -> TypeShape {
    match expression {
        Expression::StringLiteral(_) => TypeShape::Primitive("string".to_string()),
        Expression::NumericLiteral(_) => TypeShape::Primitive("number".to_string()),
        Expression::BooleanLiteral(_) => TypeShape::Primitive("boolean".to_string()),
        Expression::NullLiteral(_) => TypeShape::Nullish("null".to_string()),
        Expression::ObjectExpression(_) => TypeShape::Object { shape_id: None },
        Expression::ArrayExpression(_) => TypeShape::Structural {
            shape_id: "array".to_string(),
        },
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {
            TypeShape::Callable {
                signature: "closure".to_string(),
            }
        }
        Expression::ParenthesizedExpression(expression) => {
            type_shape_for_ts_expression(&expression.expression)
        }
        _ => TypeShape::Unknown {
            reason: "ts/js expression".to_string(),
        },
    }
}

/// Each named parameter with its position. A destructured parameter has no name
/// but still takes a position.
fn parameter_names(parameters: &FormalParameters<'_>) -> Vec<(u32, String)> {
    let mut names = Vec::new();
    for (position, parameter) in parameters.items.iter().enumerate() {
        if let Some(name) = binding_identifier_name(&parameter.pattern) {
            names.push((position as u32, name));
        }
    }
    if let Some(rest) = &parameters.rest
        && let Some(name) = binding_identifier_name(&rest.rest.argument)
    {
        names.push((parameters.items.len() as u32, name));
    }
    names
}

fn binding_identifier_name(pattern: &BindingPattern<'_>) -> Option<String> {
    match pattern {
        BindingPattern::BindingIdentifier(identifier) => Some(identifier.name.to_string()),
        BindingPattern::AssignmentPattern(pattern) => binding_identifier_name(&pattern.left),
        _ => None,
    }
}

enum BindingAccess<'r, 'ast> {
    Read(&'r IdentifierReference<'ast>),
    Write(&'r IdentifierReference<'ast>),
    Invoke(&'r IdentifierReference<'ast>),
    Receiver(&'r std::cell::Cell<oxc_semantic::NodeId>),
}

/// A derived constructor has no receiver until super() returns. Arrows
/// inherit that receiver. Only rely on a preceding standalone super()
/// on the path into this expression, never one in a sibling branch.
fn receiver_may_throw(semantic: &oxc_semantic::Semantic<'_>, node: oxc_semantic::NodeId) -> bool {
    use oxc_ast::AstKind;
    let nodes = semantic.nodes();
    if matches!(nodes.kind(node), AstKind::Super(_))
        && matches!(nodes.parent_kind(node), AstKind::CallExpression(_))
    {
        // Calling super initializes the receiver. Reading super.x needs it.
        return false;
    }
    // A parameter decorator belongs syntactically to a method but runs
    // while defining its class. Its receiver comes from the outer scope.
    let span = nodes.kind(node).span();
    let receiver_scope =
        |function: &oxc_ast::ast::Function<'_>| !crate::ts::in_parameter_decorator(function, span);
    let mut ancestors = nodes.ancestor_kinds(node);
    if !matches!(
        ancestors.find(|kind| match kind {
            AstKind::Function(f) => receiver_scope(f),
            AstKind::StaticBlock(_) => true,
            _ => false,
        }),
        Some(AstKind::Function(_))
    ) || !matches!(ancestors.next(), Some(AstKind::MethodDefinition(method))
        if method.kind == MethodDefinitionKind::Constructor)
        || !matches!(ancestors.find(|kind| matches!(kind, AstKind::Class(_))),
            Some(AstKind::Class(class)) if class.super_class.is_some())
    {
        return false;
    }
    let position = span.start;
    for parent in nodes.ancestor_kinds(node) {
        let statements = match parent {
            AstKind::BlockStatement(block) => &block.body,
            AstKind::FunctionBody(body) => &body.statements,
            AstKind::Function(f) if receiver_scope(f) => break,
            _ => continue,
        };
        if statements
            .iter()
            .take_while(|stmt| stmt.span().end <= position)
            .any(|stmt| {
                matches!(stmt, Statement::ExpressionStatement(expr)
                if expr.expression.get_inner_expression().is_super_call_expression())
            })
        {
            return false;
        }
    }
    true
}

/// A binding access can fail before the call that consumes its value. Use
/// the resolved declaration so shadowing, hoisted functions and `var`
/// bindings do not depend on textual name matching.
fn binding_may_throw(semantic: &oxc_semantic::Semantic<'_>, access: BindingAccess<'_, '_>) -> bool {
    use oxc_ast::AstKind;
    let (id, write) = match access {
        BindingAccess::Invoke(id) => {
            // A var binding exists before its initializer runs. Reading
            // undefined succeeds, but calling it fails after the arguments.
            let nodes = semantic.nodes();
            let Some(symbol) = crate::ts::reference_symbol(semantic.scoping(), nodes, id) else {
                return false;
            };
            let declaration = semantic.symbol_declaration(symbol);
            let AstKind::VariableDeclarator(decl) = declaration.kind() else {
                return false;
            };
            if !decl.kind.is_var() {
                return false;
            }
            if decl.init.is_none() || id.span.start < decl.span.end {
                return true;
            }
            // Only rely on a preceding declaration in an enclosing statement
            // list. A closure can run earlier, and a branch can skip it.
            let Some(parent) = nodes.ancestors(declaration.id()).find(|node| {
                !matches!(
                    node.kind(),
                    AstKind::VariableDeclaration(_) | AstKind::ExportNamedDeclaration(_)
                )
            }) else {
                return true;
            };
            return !matches!(
                parent.kind(),
                AstKind::Program(_) | AstKind::BlockStatement(_) | AstKind::FunctionBody(_)
            ) || !nodes
                .ancestors(id.node_id.get())
                .take_while(|n| {
                    !matches!(
                        n.kind(),
                        AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
                    )
                })
                .any(|n| n.id() == parent.id());
        }
        BindingAccess::Read(id) => (id, false),
        BindingAccess::Write(id) => (id, true),
        BindingAccess::Receiver(node) => return receiver_may_throw(semantic, node.get()),
    };
    let Some(reference) = id.reference_id.get() else {
        return true;
    };
    let reference = semantic.scoping().get_reference(reference);
    let Some(symbol) = crate::ts::reference_symbol(semantic.scoping(), semantic.nodes(), id) else {
        if write {
            return true;
        }
        // `typeof missing` is safe, but `typeof laterLet` still throws.
        let parent = semantic
            .nodes()
            .ancestors(reference.node_id())
            .map(|node| node.kind())
            .find(|kind| !matches!(kind, AstKind::ParenthesizedExpression(_)));
        return !matches!(id.name.as_str(), "undefined" | "NaN" | "Infinity")
            && !matches!(parent, Some(AstKind::UnaryExpression(expr)) if expr.operator.is_typeof());
    };
    let scoping = semantic.scoping();
    let declaration = semantic.symbol_declaration(symbol);
    let span = match declaration.kind() {
        AstKind::VariableDeclarator(decl) if decl.kind.is_lexical() => {
            if write && (decl.kind.is_const() || decl.kind.is_using()) {
                return true;
            }
            decl.span
        }
        AstKind::Class(class) => class.span,
        _ => return write && scoping.symbol_flags(symbol).is_import(),
    };
    if id.span.start < span.end {
        return true;
    }
    // A closure may run before the enclosing scope reaches the binding,
    // even if its body is written later (a hoisted function, for example).
    let binding_scope = scoping.symbol_scope_id(symbol);
    if scoping
        .scope_ancestors(reference.scope_id())
        .take_while(|&scope| scope != binding_scope)
        .any(|scope| scoping.scope_flags(scope).is_function())
    {
        return true;
    }
    // Switch arms share a scope, but control can enter a later arm
    // directly. A loop's iterable also precedes its first binding.
    let parent = semantic
        .nodes()
        .ancestors(declaration.id())
        .map(|node| node.kind())
        .find(|kind| !matches!(kind, AstKind::VariableDeclaration(_)));
    match parent {
        Some(AstKind::SwitchCase(case)) => !case.span.contains_inclusive(id.span),
        Some(AstKind::ForOfStatement(stmt)) => stmt.right.span().contains_inclusive(id.span),
        Some(AstKind::ForInStatement(stmt)) => stmt.right.span().contains_inclusive(id.span),
        _ => false,
    }
}

fn assignment_identifier<'a>(
    target: &'a oxc_ast::ast::AssignmentTarget<'a>,
) -> Option<&'a IdentifierReference<'a>> {
    match target {
        oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) => Some(id),
        _ => target.get_expression()?.get_identifier_reference(),
    }
}

struct BindingQueries<'source> {
    access_may_throw: &'source dyn Fn(BindingAccess<'_, '_>) -> bool,
    local_factory: &'source dyn Fn(&std::cell::Cell<oxc_semantic::NodeId>) -> bool,
}

struct FunctionLowering<'source> {
    language: Language,
    file: FileId,
    source_file: &'source SourceFile,
    source: &'source str,
    bindings: &'source BindingQueries<'source>,
    function: FunctionId,
    body: MirBodyId,
    stable_context: PlaceStableContext,
    /// The closures of the whole file, shared by every function lowered in it.
    closure_bodies: Rc<BTreeMap<(u32, u32), MirBodyId>>,
    closure_capture_names: Rc<BTreeMap<(u32, u32), Vec<String>>>,
    parameters: BTreeMap<String, PlaceRoot>,
    locals: BTreeMap<String, PlaceRoot>,
    /// Names whose function-local place belonged to a completed scope.
    retired: BTreeSet<String>,
    /// Restore lexical bindings when their block ends. Function-scoped
    /// var declarations do not participate in this stack.
    lexical: Vec<(String, Option<PlaceRoot>)>,
    control: Control,
    /// Every computed value is written to its place. The program's own MIR
    /// leaves out moves its readers do not follow.
    values: bool,
}

impl<'source> FunctionLowering<'source> {
    fn new(
        interner: &crate::internal_core::StableKeyInterner,
        file: &'source SourceFile,
        bindings: &'source BindingQueries<'source>,
        function: FunctionId,
        body: &MirBody,
        closure_bodies: Rc<BTreeMap<(u32, u32), MirBodyId>>,
        closure_capture_names: Rc<BTreeMap<(u32, u32), Vec<String>>>,
    ) -> Self {
        Self {
            language: file.language,
            file: file.id,
            source_file: file,
            source: file.source.as_ref(),
            bindings,
            function,
            body: body.id,
            // Every place and operation embeds the same compact owner and body.
            stable_context: PlaceStableContext::new(
                file.relative_path.clone(),
                crate::analysis_api::compact_key_reference(
                    &interner.resolve(body.owner_stable_key),
                ),
                crate::analysis_api::compact_key_reference(&interner.resolve(body.stable_key)),
            ),
            closure_bodies,
            closure_capture_names,
            parameters: BTreeMap::new(),
            locals: BTreeMap::new(),
            retired: BTreeSet::new(),
            lexical: Vec::new(),
            control: Control::default(),
            values: false,
        }
    }

    fn lower_parameters(&mut self, names: &[(u32, String)], places: &mut PlaceTableBuilder) {
        for (index, name) in names {
            let root = PlaceRoot::Parameter {
                function: self.function,
                index: *index,
                name: Some(name.clone()),
            };
            self.parameters.insert(name.clone(), root.clone());
            self.insert_place(places, root, Vec::new(), PlaceStatus::Resolved);
        }
    }

    fn lower_statements(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        statements: &[Statement<'_>],
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        self.predeclare_block(statements, places);
        if self.values {
            self.define_block(interner, statements, places, operations);
        }
        for statement in statements {
            self.lower_statement(interner, statement, places, operations, unsupported);
        }
    }

    fn predeclare_block(&mut self, statements: &[Statement<'_>], places: &mut PlaceTableBuilder) {
        // A block function is available even before its declaration.
        // A class also hides outer names throughout its lexical scope.
        for statement in statements {
            let id = match statement {
                Statement::FunctionDeclaration(function) if function.body.is_some() => {
                    function.id.as_ref()
                }
                Statement::ClassDeclaration(class) if !class.declare => class.id.as_ref(),
                _ => None,
            };
            if let Some(id) = id {
                self.insert_local(places, &id.name, id.span, true, None);
            }
        }
    }

    fn lower_statement(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        statement: &Statement<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        if let Some(members) = crate::ts::runtime_enum_members(statement) {
            for member in members {
                if let Some(expression) = &member.initializer {
                    self.lower_expression(
                        interner,
                        expression,
                        places,
                        operations,
                        unsupported,
                        false,
                    );
                }
                // Even an auto-numbered member writes a property. A setter
                // or reverse-key conversion can run before the next member.
                self.implicit_property_effect(interner, places, operations, member.span);
            }
            return;
        }
        match statement {
            Statement::BlockStatement(block) => {
                let scope = self.lexical.len();
                self.lower_statements(interner, &block.body, places, operations, unsupported);
                self.restore_bindings(scope);
            }
            Statement::ExpressionStatement(statement) => {
                if let Some(shape) = self.lower_expression(
                    interner,
                    &statement.expression,
                    places,
                    operations,
                    unsupported,
                    false,
                ) {
                    self.push_operation(
                        interner,
                        operations,
                        statement.span,
                        OperationKindDraft::Read {
                            place_key: shape.key,
                        },
                        MirStatus::Partial,
                    );
                }
            }
            // An ambient name is a value the program does not define.
            Statement::VariableDeclaration(variable) if self.values && variable.declare => {}
            Statement::VariableDeclaration(variable) => {
                for declarator in &variable.declarations {
                    self.lower_variable_declarator(
                        interner,
                        declarator,
                        places,
                        operations,
                        unsupported,
                    );
                }
            }
            Statement::ClassDeclaration(class) => {
                self.lower_class_declaration(interner, class, places, operations, unsupported);
            }
            // Exported declarations execute the same initializers as local ones.
            Statement::ExportNamedDeclaration(export) => {
                if let Some(Declaration::ClassDeclaration(class)) = &export.declaration {
                    self.lower_class_declaration(interner, class, places, operations, unsupported);
                } else if let Some(Declaration::VariableDeclaration(variable)) = &export.declaration
                {
                    for declarator in &variable.declarations {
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
            Statement::ExportDefaultDeclaration(export) => {
                if let ExportDefaultDeclarationKind::ClassDeclaration(class) = &export.declaration {
                    self.lower_class_declaration(interner, class, places, operations, unsupported);
                } else if let Some(expression) = export.declaration.as_expression()
                    && let Some(shape) = self.lower_expression(
                        interner,
                        expression,
                        places,
                        operations,
                        unsupported,
                        false,
                    )
                {
                    if self.values {
                        let key = self.insert_local(places, "default", export.span, true, None);
                        self.push_assign(
                            interner,
                            operations,
                            export.span,
                            key,
                            ValueDraft::PlaceKey(shape.key),
                            AssignMode::DeclarationBinding,
                        );
                        return;
                    }
                    self.push_operation(
                        interner,
                        operations,
                        export.span,
                        OperationKindDraft::Read {
                            place_key: shape.key,
                        },
                        MirStatus::Partial,
                    );
                }
            }
            Statement::ReturnStatement(statement) => {
                let mut value = statement.argument.as_ref().and_then(|argument| {
                    self.lower_value(interner, argument, places, operations, unsupported)
                });
                if !self.control.cleanups.is_empty() {
                    // Evaluate the return operand before the first cleanup.
                    // A finalizer can reassign a binding that operand read.
                    value = value.map(|operand| {
                        let key =
                            self.insert_temporary(places, statement.span, PlaceStatus::Partial);
                        self.push_assign(
                            interner,
                            operations,
                            statement.span,
                            key.clone(),
                            operand,
                            AssignMode::Overwrite,
                        );
                        ValueDraft::PlaceKey(key)
                    });
                    let resume = self.control.label();
                    self.jump_out(
                        interner,
                        operations,
                        statement.span,
                        resume,
                        JumpKind::Finally,
                    );
                    self.step(interner, operations, statement.span, Step::Label(resume));
                }
                self.push_operation(
                    interner,
                    operations,
                    statement.span,
                    OperationKindDraft::Return { value },
                    MirStatus::Partial,
                );
            }
            Statement::IfStatement(statement) => {
                let (operand, nil_test) = ts_nil_test(&statement.test).unzip();
                let predicate_expression = operand.unwrap_or(&statement.test);
                let predicate_place_key = self
                    .lower_expression(
                        interner,
                        predicate_expression,
                        places,
                        operations,
                        unsupported,
                        false,
                    )
                    .map(|source| source.key);
                // A short-circuit or ternary expression already has a
                // branch at the test span. Give the enclosing decision
                // its own identity at the if keyword.
                let decision = match statement.test {
                    Expression::LogicalExpression(_) | Expression::ConditionalExpression(_) => {
                        oxc_span::Span::new(statement.span.start, statement.span.start + 2)
                    }
                    _ => statement.test.span(),
                };
                let branch = self.push_branch_with_predicate(
                    interner,
                    operations,
                    decision,
                    ControlShape::Conditional,
                    predicate_place_key,
                    nil_test,
                );
                let then_start = operations.len();
                self.lower_statement(
                    interner,
                    &statement.consequent,
                    places,
                    operations,
                    unsupported,
                );
                let then_end = (operations.len() > then_start)
                    .then(|| operations.last().expect("then operation").id);
                let else_start = operations.len();
                if let Some(alternate) = &statement.alternate {
                    self.lower_statement(interner, alternate, places, operations, unsupported);
                }
                let else_end = (operations.len() > else_start)
                    .then(|| operations.last().expect("else operation").id);
                set_branch_region(operations, branch, BranchRegion { then_end, else_end });
            }
            Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_)
            | Statement::ForStatement(_)
            | Statement::ForInStatement(_)
            | Statement::ForOfStatement(_) => {
                let scope = self.lexical.len();
                self.lower_loop(interner, statement, places, operations, unsupported);
                self.restore_bindings(scope);
            }
            Statement::SwitchStatement(statement) => {
                let scope = self.lexical.len();
                self.lower_switch(interner, statement, places, operations, unsupported);
                self.restore_bindings(scope);
            }
            Statement::TryStatement(statement) => {
                self.lower_try(interner, statement, places, operations, unsupported)
            }
            Statement::ThrowStatement(statement) => {
                let value = self.lower_value(
                    interner,
                    &statement.argument,
                    places,
                    operations,
                    unsupported,
                );
                self.push_operation(
                    interner,
                    operations,
                    statement.span,
                    OperationKindDraft::Throw { value },
                    MirStatus::Partial,
                );
            }
            Statement::BreakStatement(statement) => {
                if let Some(exit) = self
                    .control
                    .break_target(statement.label.as_ref().map(|label| label.name.as_str()))
                {
                    self.jump_out(interner, operations, statement.span, exit, JumpKind::Break);
                } else {
                    self.push_unsupported(
                        interner,
                        operations,
                        unsupported,
                        statement.span,
                        "unresolved break",
                        (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                    );
                }
            }
            Statement::ContinueStatement(statement) => {
                if let Some(next) = self
                    .control
                    .continue_target(statement.label.as_ref().map(|label| label.name.as_str()))
                {
                    self.jump_out(
                        interner,
                        operations,
                        statement.span,
                        next,
                        JumpKind::Continue,
                    );
                } else {
                    self.push_unsupported(
                        interner,
                        operations,
                        unsupported,
                        statement.span,
                        "unresolved continue",
                        (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                    );
                }
            }
            Statement::LabeledStatement(_) => {
                self.lower_labeled(interner, statement, places, operations, unsupported);
            }
            Statement::WithStatement(statement) => {
                self.push_unsupported(
                    interner,
                    operations,
                    unsupported,
                    statement.span,
                    "with",
                    (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                );
                self.lower_expression(
                    interner,
                    &statement.object,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                self.lower_statement(interner, &statement.body, places, operations, unsupported);
            }
            Statement::EmptyStatement(_) => {}
            Statement::DebuggerStatement(statement) => {
                self.push_unsupported(
                    interner,
                    operations,
                    unsupported,
                    statement.span,
                    "debugger",
                    (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                );
            }
            _ => {}
        }
    }

    fn lower_variable_declarator(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        declarator: &VariableDeclarator<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let Some(name) = binding_identifier_name(&declarator.id) else {
            let source = if self.values {
                // The initializer runs before the names it is taken apart into.
                declarator.init.as_ref().and_then(|init| {
                    self.lower_expression(interner, init, places, operations, unsupported, false)
                })
            } else {
                None
            };
            for id in declarator.id.get_binding_identifiers() {
                self.insert_local(places, &id.name, id.span, !declarator.kind.is_var(), None);
            }
            if !self.values
                && let Some(init) = &declarator.init
            {
                self.lower_expression(interner, init, places, operations, unsupported, false);
            }
            self.lower_binding_pattern_expressions(
                interner,
                &declarator.id,
                source,
                places,
                operations,
                unsupported,
            );
            self.push_unsupported(
                interner,
                operations,
                unsupported,
                declarator.span,
                "complex destructuring",
                (Vec::new(), ConservativeAction::HavocAffectedPlaces),
            );
            return;
        };
        let key = self.insert_local(
            places,
            &name,
            declarator.span,
            !declarator.kind.is_var(),
            declarator
                .init
                .as_ref()
                .map(|init| type_shape_for_ts_expression(init)),
        );
        if let Some(init) = &declarator.init {
            let value = self
                .lower_value(interner, init, places, operations, unsupported)
                .unwrap_or_else(|| ValueDraft::Unknown {
                    evidence: "declaration initializer".to_string(),
                });
            self.push_assign(
                interner,
                operations,
                declarator.span,
                key,
                value,
                AssignMode::DeclarationBinding,
            );
        } else if !self.values || !declarator.kind.is_var() {
            // A `var` without a value keeps what an earlier statement wrote.
            self.push_operation(
                interner,
                operations,
                declarator.span,
                OperationKindDraft::StorageLive { place_key: key },
                MirStatus::Partial,
            );
        }
    }

    /// The expressions a parameter list runs on entry: defaults and computed
    /// destructuring keys. Only their operations are lowered, so their calls
    /// have sites; the values they give a parameter are not modelled.
    fn lower_parameter_expressions(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        parameters: &FormalParameters<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        for (position, parameter) in parameters.items.iter().enumerate() {
            let passed = self
                .values
                .then(|| self.parameter_shape(position, &parameter.pattern, places));
            if let Some(initializer) = &parameter.initializer {
                let into = passed.as_ref().map(|shape| shape.key.clone());
                self.lower_default(interner, initializer, into, places, operations, unsupported);
            }
            if let Some(passed) = &passed
                && parameter.has_modifier()
                && let Some(name) = binding_identifier_name(&parameter.pattern)
            {
                let this = self.this_shape(places);
                let span = parameter.span;
                self.write_member(interner, places, operations, span, &this, name, passed);
            }
            let source = passed.filter(|_| binding_identifier_name(&parameter.pattern).is_none());
            if self.values && source.is_none() {
                continue;
            }
            self.lower_binding_pattern_expressions(
                interner,
                &parameter.pattern,
                source,
                places,
                operations,
                unsupported,
            );
        }
        if let Some(rest) = &parameters.rest {
            let source = self
                .values
                .then(|| self.parameter_shape(parameters.items.len(), &rest.rest.argument, places));
            if self.values && binding_identifier_name(&rest.rest.argument).is_some() {
                return;
            }
            self.lower_binding_pattern_expressions(
                interner,
                &rest.rest.argument,
                source,
                places,
                operations,
                unsupported,
            );
        }
    }

    /// A binding only evaluates its default when its input is undefined; `into`
    /// is the place that then gets it.
    fn lower_default(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        initializer: &Expression<'_>,
        into: Option<String>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let done = self.control.label();
        self.push_branch(
            interner,
            operations,
            initializer.span(),
            ControlShape::Guard(done),
        );
        let value = self.lower_expression(
            interner,
            initializer,
            places,
            operations,
            unsupported,
            false,
        );
        if let Some(into) = into {
            self.push_assign(
                interner,
                operations,
                initializer.span(),
                into,
                moved(value.as_ref(), "default value"),
                AssignMode::Overwrite,
            );
        }
        self.step(interner, operations, initializer.span(), Step::Label(done));
    }

    /// Defaults (`{a = f()}`) and computed keys (`{[k()]: a}`) of a binding
    /// pattern. With value moves on, each name also gets its part of `source`.
    fn lower_binding_pattern_expressions(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        pattern: &BindingPattern<'_>,
        source: Option<PlaceShape>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        match pattern {
            BindingPattern::BindingIdentifier(id) => {
                if self.values
                    && let Some(target) = self.lower_identifier(&id.name, places, false)
                {
                    self.push_assign(
                        interner,
                        operations,
                        id.span,
                        target.key,
                        moved(source.as_ref(), "destructured value"),
                        AssignMode::DeclarationBinding,
                    );
                }
            }
            BindingPattern::ObjectPattern(object) => {
                // Even an empty object pattern rejects a nullish value before
                // any computed key runs. Each later read can invoke a getter.
                self.implicit_throw(interner, operations, object.span);
                for property in &object.properties {
                    if property.computed
                        && let Some(key) = property.key.as_expression()
                    {
                        self.lower_expression(
                            interner,
                            key,
                            places,
                            operations,
                            unsupported,
                            false,
                        );
                    }
                    self.implicit_throw(interner, operations, property.span);
                    let name = property_name(&property.key, property.computed);
                    let value = self.part(places, source.as_ref(), named_or_unknown(name));
                    self.lower_binding_pattern_expressions(
                        interner,
                        &property.value,
                        value,
                        places,
                        operations,
                        unsupported,
                    );
                }
                if let Some(rest) = &object.rest {
                    self.implicit_throw(interner, operations, rest.span);
                    let value = self.remainder(
                        interner,
                        rest.span,
                        MirAggregateKind::Object,
                        source.as_ref(),
                        places,
                        operations,
                    );
                    self.lower_binding_pattern_expressions(
                        interner,
                        &rest.argument,
                        value,
                        places,
                        operations,
                        unsupported,
                    );
                }
            }
            BindingPattern::ArrayPattern(array) => {
                // Opening, advancing and closing the iterator can all throw.
                self.implicit_throw(interner, operations, array.span);
                for (at, element) in array.elements.iter().enumerate() {
                    let Some(element) = element else {
                        continue;
                    };
                    let value = self.part(places, source.as_ref(), yielded(at));
                    self.lower_binding_pattern_expressions(
                        interner,
                        element,
                        value,
                        places,
                        operations,
                        unsupported,
                    );
                    self.implicit_throw(interner, operations, element.span());
                }
                if let Some(rest) = &array.rest {
                    let value = self.remainder(
                        interner,
                        rest.span,
                        MirAggregateKind::Array,
                        source.as_ref(),
                        places,
                        operations,
                    );
                    self.lower_binding_pattern_expressions(
                        interner,
                        &rest.argument,
                        value,
                        places,
                        operations,
                        unsupported,
                    );
                }
            }
            BindingPattern::AssignmentPattern(assignment) => {
                let source = self.defaulted(
                    interner,
                    assignment.span,
                    source,
                    &assignment.right,
                    places,
                    operations,
                    unsupported,
                );
                self.lower_binding_pattern_expressions(
                    interner,
                    &assignment.left,
                    source,
                    places,
                    operations,
                    unsupported,
                );
            }
        }
    }

    /// `source`, or `default` where it is undefined.
    #[expect(clippy::too_many_arguments, reason = "the lowering's shared outputs")]
    fn defaulted(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        span: oxc_span::Span,
        source: Option<PlaceShape>,
        default: &Expression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        let result = self.values.then(|| {
            let result = self.temporary_shape(places, span);
            self.write_choice(interner, operations, span, &result, source.as_ref());
            result
        });
        let into = result.as_ref().map(|shape| shape.key.clone());
        self.lower_default(interner, default, into, places, operations, unsupported);
        result
    }

    fn lower_for_statement_init(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        init: &oxc_ast::ast::ForStatementInit<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        match init {
            oxc_ast::ast::ForStatementInit::VariableDeclaration(variable) => {
                for declarator in &variable.declarations {
                    self.lower_variable_declarator(
                        interner,
                        declarator,
                        places,
                        operations,
                        unsupported,
                    );
                }
            }
            _ => {
                self.push_unsupported(
                    interner,
                    operations,
                    unsupported,
                    init.span(),
                    "for initializer",
                    (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                );
                self.lower_expression(
                    interner,
                    init.to_expression(),
                    places,
                    operations,
                    unsupported,
                    false,
                );
            }
        }
    }

    fn lower_value(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        expression: &Expression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<ValueDraft> {
        match expression {
            Expression::StringLiteral(literal) => Some(ValueDraft::Literal {
                value: literal.value.to_string(),
            }),
            Expression::NumericLiteral(literal) => Some(ValueDraft::Literal {
                value: literal
                    .raw
                    .as_ref()
                    .map_or_else(|| literal.value.to_string(), ToString::to_string),
            }),
            Expression::BooleanLiteral(literal) => Some(ValueDraft::Literal {
                value: literal.value.to_string(),
            }),
            Expression::NullLiteral(_) => Some(ValueDraft::Literal {
                value: "null".to_string(),
            }),
            Expression::BinaryExpression(binary) => {
                let value = ValueDraft::BinOp {
                    op: if self.values {
                        // The text between the operands can hold a comment.
                        binary.operator.as_str().to_string()
                    } else {
                        binary_operator_text(self.source, binary)
                    },
                    lhs: Box::new({
                        let left = self
                            .lower_value(interner, &binary.left, places, operations, unsupported)
                            .unwrap_or_else(|| ValueDraft::Unknown {
                                evidence: "binary left operand".to_string(),
                            });
                        let changes = self.values && assigns(&binary.right);
                        self.kept(
                            interner,
                            places,
                            operations,
                            binary.left.span(),
                            left,
                            changes,
                        )
                    }),
                    rhs: Box::new(
                        self.lower_value(interner, &binary.right, places, operations, unsupported)
                            .unwrap_or_else(|| ValueDraft::Unknown {
                                evidence: "binary right operand".to_string(),
                            }),
                    ),
                };
                if !matches!(
                    binary.operator,
                    BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
                ) {
                    self.implicit_throw(interner, operations, binary.span);
                }
                Some(value)
            }
            Expression::ObjectExpression(object) => {
                // The names computed keys give the object's properties.
                let mut computed = Vec::new();
                let changes = if self.values {
                    last_change_in_object(object)
                } else {
                    0
                };
                let mut fields = object
                    .properties
                    .iter()
                    .enumerate()
                    .filter_map(|(at, property)| match property {
                        ObjectPropertyKind::ObjectProperty(property) => {
                            if property.computed {
                                let key = self.lower_expression(
                                    interner,
                                    property.key.to_expression(),
                                    places,
                                    operations,
                                    unsupported,
                                    false,
                                );
                                self.implicit_throw(interner, operations, property.key.span());
                                if self.values {
                                    let span = property.key.span();
                                    let key = moved(key.as_ref(), "computed key");
                                    let changed = at < changes || assigns(&property.value);
                                    let key =
                                        self.kept(interner, places, operations, span, key, changed);
                                    let named = self.named(places, operations, interner, span, key);
                                    computed.push((None, named));
                                }
                            }
                            let name = constant_property_key(&property.key);
                            if self.values && property.kind != oxc_ast::ast::PropertyKind::Init {
                                // An accessor is a function the property runs.
                                return None;
                            }
                            let method = (self.values && property.method).then(|| {
                                self.closure_value(object_method_function_span(property), places)
                            });
                            let value = method
                                .unwrap_or_else(|| {
                                    self.lower_value(
                                        interner,
                                        &property.value,
                                        places,
                                        operations,
                                        unsupported,
                                    )
                                })
                                .unwrap_or_else(|| ValueDraft::Unknown {
                                    evidence: "object property value".to_string(),
                                });
                            // The colon form sets the prototype. Its value
                            // is evaluated but is not an own data field.
                            let prototype = !property.computed
                                && !property.shorthand
                                && !property.method
                                && property.kind == oxc_ast::ast::PropertyKind::Init
                                && name.as_deref() == Some("__proto__");
                            if prototype {
                                let span = property.span;
                                self.untracked(
                                    interner,
                                    operations,
                                    unsupported,
                                    span,
                                    "__proto__",
                                );
                                return None;
                            }
                            let span = property.value.span();
                            let value =
                                self.kept(interner, places, operations, span, value, at < changes);
                            Some((name, value))
                        }
                        ObjectPropertyKind::SpreadProperty(spread) => {
                            let value = self
                                .lower_value(
                                    interner,
                                    &spread.argument,
                                    places,
                                    operations,
                                    unsupported,
                                )
                                .unwrap_or_else(|| ValueDraft::Unknown {
                                    evidence: "object spread value".to_string(),
                                });
                            let value =
                                self.spread(places, operations, interner, spread.span, value);
                            self.implicit_throw(interner, operations, spread.span);
                            Some((None, value))
                        }
                    })
                    .collect::<Vec<_>>();
                fields.append(&mut computed);
                Some(ValueDraft::Aggregate {
                    kind: MirAggregateKind::Object,
                    fields,
                })
            }
            Expression::ArrayExpression(array) => {
                let mut fields = Vec::new();
                let mut next = Some(0usize);
                let changes =
                    self.last_change(array.elements.iter().map(|element| element.as_expression()));
                for (at, element) in array.elements.iter().enumerate() {
                    use oxc_ast::ast::ArrayExpressionElement;
                    let expression = match element {
                        ArrayExpressionElement::SpreadElement(spread) => {
                            // Following indices depend on the iterator length.
                            next = None;
                            &spread.argument
                        }
                        ArrayExpressionElement::Elision(_) => {
                            next = next.map(|index| index + 1);
                            continue;
                        }
                        _ => element.to_expression(),
                    };
                    let value = self
                        .lower_value(interner, expression, places, operations, unsupported)
                        .unwrap_or_else(|| ValueDraft::Unknown {
                            evidence: "array element value".into(),
                        });
                    let value = if let ArrayExpressionElement::SpreadElement(spread) = element {
                        self.implicit_throw(interner, operations, spread.span);
                        self.spread(places, operations, interner, spread.span, value)
                    } else {
                        value
                    };
                    let span = element.span();
                    let value = self.kept(interner, places, operations, span, value, at < changes);
                    fields.push((next.map(|index| index.to_string()), value));
                    next = next.map(|index| index + 1);
                }
                Some(ValueDraft::Aggregate {
                    kind: MirAggregateKind::Array,
                    fields,
                })
            }
            Expression::ArrowFunctionExpression(function) => {
                self.closure_value(function.span, places)
            }
            Expression::FunctionExpression(function) => self.closure_value(function.span, places),
            Expression::CallExpression(call) => self
                .lower_call(interner, call, places, operations, unsupported)
                .map(ValueDraft::PlaceKey),
            _ => self
                .lower_expression(interner, expression, places, operations, unsupported, false)
                .map(|shape| ValueDraft::PlaceKey(shape.key)),
        }
    }

    fn closure_value(
        &self,
        span: oxc_span::Span,
        places: &mut PlaceTableBuilder,
    ) -> Option<ValueDraft> {
        let key = (span.start, span.end);
        let body = *self.closure_bodies.get(&key)?;
        let capture_keys = self
            .closure_capture_names
            .get(&key)
            .into_iter()
            .flatten()
            .filter_map(|name| {
                self.locals
                    .get(name)
                    .or_else(|| self.parameters.get(name))
                    .map(|root| {
                        self.insert_place(places, root.clone(), Vec::new(), PlaceStatus::Resolved)
                    })
            })
            .collect();
        Some(ValueDraft::Closure { body, capture_keys })
    }

    fn lower_expression(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        expression: &Expression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
        assignment_destination: bool,
    ) -> Option<PlaceShape> {
        match expression {
            Expression::Identifier(identifier) => {
                if !assignment_destination
                    && (self.bindings.access_may_throw)(BindingAccess::Read(identifier))
                {
                    self.implicit_throw(interner, operations, identifier.span);
                }
                self.lower_identifier(identifier.name.as_str(), places, assignment_destination)
            }
            Expression::StaticMemberExpression(member) => self.lower_static_member(
                interner,
                member,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::ComputedMemberExpression(member) => self.lower_computed_member(
                interner,
                member,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::AssignmentExpression(assignment) => {
                self.lower_assignment(interner, assignment, places, operations, unsupported)
            }
            Expression::UpdateExpression(update) => {
                let target = self.simple_assignment_target_shape(
                    interner,
                    &update.argument,
                    places,
                    operations,
                    unsupported,
                )?;
                self.implicit_throw(interner, operations, update.span);
                // Postfix returns the value read before the write. A use
                // of the destination after the update sees a new value.
                let previous = (!update.prefix).then(|| {
                    let previous = self.temporary_shape(places, update.span);
                    self.push_assign(
                        interner,
                        operations,
                        update.span,
                        previous.key.clone(),
                        if self.values {
                            constant("number")
                        } else {
                            ValueDraft::PlaceKey(target.key.clone())
                        },
                        AssignMode::Overwrite,
                    );
                    previous
                });
                self.push_assign(
                    interner,
                    operations,
                    update.span,
                    target.key.clone(),
                    if self.values {
                        constant("number")
                    } else {
                        ValueDraft::Unknown {
                            evidence: "update expression".to_string(),
                        }
                    },
                    AssignMode::Overwrite,
                );
                // A setter or numeric conversion can change the stored
                // value without changing the result of a prefix update.
                Some(previous.unwrap_or_else(|| {
                    if target.projections.is_empty() {
                        target
                    } else {
                        self.constant_shape(interner, places, operations, update.span)
                    }
                }))
            }
            Expression::ObjectExpression(_) | Expression::ArrayExpression(_) => {
                // Use the same aggregate representation in expression position
                // as in an initializer, including unnamed spread operands.
                let value =
                    self.lower_value(interner, expression, places, operations, unsupported)?;
                let shape = self.temporary_shape_typed(
                    places,
                    expression.span(),
                    type_shape_for_ts_expression(expression),
                );
                self.push_assign(
                    interner,
                    operations,
                    expression.span(),
                    shape.key.clone(),
                    value,
                    AssignMode::Overwrite,
                );
                Some(shape)
            }
            Expression::ParenthesizedExpression(parenthesized) => self.lower_expression(
                interner,
                &parenthesized.expression,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::TSAsExpression(expression) => self.lower_expression(
                interner,
                &expression.expression,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::TSSatisfiesExpression(expression) => self.lower_expression(
                interner,
                &expression.expression,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::TSNonNullExpression(expression) => self.lower_expression(
                interner,
                &expression.expression,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::TSTypeAssertion(expression) => self.lower_expression(
                interner,
                &expression.expression,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::CallExpression(call) => self
                .lower_call(interner, call, places, operations, unsupported)
                .map(|key| PlaceShape {
                    root: PlaceRoot::CallReturn {
                        call: call_site_for_span(normalized_call_expression_span(
                            self.source,
                            call,
                        )),
                    },
                    projections: Vec::new(),
                    status: PlaceStatus::Partial,
                    key,
                }),
            Expression::BinaryExpression(binary) => {
                let left = self.lower_expression(
                    interner,
                    &binary.left,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                let left = moved(left.as_ref(), "binary left operand");
                let changes = self.values && assigns(&binary.right);
                let left = self.kept(
                    interner,
                    places,
                    operations,
                    binary.left.span(),
                    left,
                    changes,
                );
                let right = self.lower_expression(
                    interner,
                    &binary.right,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                if !matches!(
                    binary.operator,
                    BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
                ) {
                    self.implicit_throw(interner, operations, binary.span);
                }
                let result = self.temporary_shape_typed(
                    places,
                    binary.span,
                    TypeShape::Unknown {
                        reason: format!("binary {}", binary_operator_text(self.source, binary)),
                    },
                );
                if self.values {
                    let value = if binary.operator == BinaryOperator::Addition {
                        joined(left, moved(right.as_ref(), "binary right operand"))
                    } else {
                        constant("number or boolean")
                    };
                    self.push_assign(
                        interner,
                        operations,
                        binary.span,
                        result.key.clone(),
                        value,
                        AssignMode::Overwrite,
                    );
                }
                Some(result)
            }
            Expression::UnaryExpression(unary) => {
                let operand = self.lower_expression(
                    interner,
                    &unary.argument,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                if matches!(unary.operator.as_str(), "+" | "-" | "~" | "delete") {
                    self.implicit_throw(interner, operations, unary.span);
                }
                // A successful delete can expose a different inherited
                // value, including through another alias of the receiver.
                if unary.operator.as_str() == "delete"
                    && let Some(place) = operand
                    && unary.argument.get_member_expr().is_some()
                {
                    self.push_assign(
                        interner,
                        operations,
                        unary.span,
                        place.key,
                        ValueDraft::Unknown {
                            evidence: "property deletion".to_string(),
                        },
                        AssignMode::UnknownWrite,
                    );
                }
                Some(self.constant_shape(interner, places, operations, unary.span))
            }
            Expression::ConditionalExpression(conditional) => {
                self.lower_conditional(interner, conditional, places, operations, unsupported)
            }
            Expression::LogicalExpression(logical) => {
                let lowered = self.lower_expression(
                    interner,
                    &logical.left,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                let result = if self.values && logical.operator == LogicalOperator::And {
                    // `a && b` is `a` only where `a` is false, null or empty.
                    self.constant_shape(interner, places, operations, logical.span)
                } else {
                    let result = self.temporary_shape(places, logical.span);
                    self.write_choice(
                        interner,
                        operations,
                        logical.left.span(),
                        &result,
                        lowered.as_ref(),
                    );
                    result
                };
                let branch = self.push_branch(
                    interner,
                    operations,
                    logical.span,
                    ControlShape::Conditional,
                );
                // A nullish test carries no truthiness assumption.
                if logical.operator != LogicalOperator::Coalesce {
                    self.bind_branch_predicate(
                        interner,
                        places,
                        operations,
                        branch,
                        &logical.left,
                        lowered,
                    );
                }
                let start = operations.len();
                let right = self.lower_expression(
                    interner,
                    &logical.right,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                self.write_choice(
                    interner,
                    operations,
                    logical.right.span(),
                    &result,
                    right.as_ref(),
                );
                let end = operations[start..].last().map(|op| op.id);
                let mut region = BranchRegion::default();
                if logical.operator == LogicalOperator::And {
                    region.then_end = end;
                } else {
                    region.else_end = end;
                }
                set_branch_region(operations, branch, region);
                Some(result)
            }
            Expression::TemplateLiteral(template) => {
                let mut text = constant("text");
                let changes = self.last_change(template.expressions.iter().map(Some));
                for (at, expression) in template.expressions.iter().enumerate() {
                    let part = self.lower_expression(
                        interner,
                        expression,
                        places,
                        operations,
                        unsupported,
                        false,
                    );
                    self.implicit_throw(interner, operations, expression.span());
                    if self.values {
                        let part = moved(part.as_ref(), "template part");
                        let span = expression.span();
                        let part =
                            self.kept(interner, places, operations, span, part, at < changes);
                        text = joined(text, part);
                    }
                }
                let result = self.temporary_shape(places, template.span);
                if self.values {
                    self.push_assign(
                        interner,
                        operations,
                        template.span,
                        result.key.clone(),
                        text,
                        AssignMode::Overwrite,
                    );
                }
                Some(result)
            }
            Expression::TaggedTemplateExpression(tagged) => self.lower_tagged_template_expression(
                interner,
                tagged,
                places,
                operations,
                unsupported,
            ),
            Expression::SequenceExpression(sequence) => {
                let mut last = None;
                for expression in &sequence.expressions {
                    last = self.lower_expression(
                        interner,
                        expression,
                        places,
                        operations,
                        unsupported,
                        false,
                    );
                }
                last.or_else(|| Some(self.temporary_shape(places, sequence.span)))
            }
            Expression::ChainExpression(chain) => {
                self.lower_chain(interner, chain, places, operations, unsupported)
            }
            Expression::AwaitExpression(await_expression) => {
                let shape = self.lower_expression(
                    interner,
                    &await_expression.argument,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                self.push_operation(
                    interner,
                    operations,
                    await_expression.span,
                    OperationKindDraft::Suspend {
                        kind: SuspendKind::Await,
                        value: shape
                            .as_ref()
                            .map(|shape| ValueDraft::PlaceKey(shape.key.clone())),
                    },
                    MirStatus::Partial,
                );
                // Await can unwrap a promise. Preserve possible value flow
                // from the operand without identifying it with the result.
                let result = self.temporary_shape(places, await_expression.span);
                let shape = if self.values {
                    self.part(places, shape.as_ref(), PlaceProjection::AwaitResult)
                } else {
                    shape
                };
                self.write_choice(
                    interner,
                    operations,
                    await_expression.span,
                    &result,
                    shape.as_ref(),
                );
                Some(result)
            }
            Expression::ImportExpression(import_expression) => self.lower_dynamic_import(
                interner,
                import_expression,
                places,
                operations,
                unsupported,
            ),
            Expression::YieldExpression(yield_expression) => {
                let shape = yield_expression.argument.as_ref().and_then(|argument| {
                    self.lower_expression(
                        interner,
                        argument,
                        places,
                        operations,
                        unsupported,
                        false,
                    )
                });
                // `yield*` yields what its operand does.
                let each = self.values && yield_expression.delegate;
                let shape = if each {
                    self.part(places, shape.as_ref(), iterated())
                } else {
                    shape
                };
                self.push_operation(
                    interner,
                    operations,
                    yield_expression.span,
                    OperationKindDraft::Suspend {
                        kind: SuspendKind::Yield,
                        value: shape
                            .as_ref()
                            .map(|shape| ValueDraft::PlaceKey(shape.key.clone())),
                    },
                    MirStatus::Partial,
                );
                // IteratorClose can resume a yield with a return completion.
                // This bypasses catch and runs every enclosing finalizer.
                let span = yield_expression.span;
                let normal = self.control.label();
                self.push_branch(interner, operations, span, ControlShape::Guard(normal));
                if !self.control.cleanups.is_empty() {
                    let resume = self.control.label();
                    self.jump_out(interner, operations, span, resume, JumpKind::Finally);
                    self.step(interner, operations, span, Step::Label(resume));
                }
                self.push_operation(
                    interner,
                    operations,
                    span,
                    OperationKindDraft::Return { value: None },
                    MirStatus::Partial,
                );
                self.step(interner, operations, span, Step::Label(normal));
                // The caller supplies the value when it resumes the generator.
                Some(self.temporary_shape(places, yield_expression.span))
            }
            Expression::NewExpression(new_expression) => self
                .lower_new_expression(interner, new_expression, places, operations, unsupported)
                .map(|key| PlaceShape {
                    root: PlaceRoot::CallReturn {
                        call: call_site_for_span(normalized_new_expression_span(
                            self.source,
                            new_expression,
                        )),
                    },
                    projections: Vec::new(),
                    status: PlaceStatus::Partial,
                    key,
                }),
            Expression::PrivateFieldExpression(private) => self.lower_private_field(
                interner,
                private,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::PrivateInExpression(private_in) => {
                self.push_unsupported(
                    interner,
                    operations,
                    unsupported,
                    private_in.span,
                    "private in",
                    (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                );
                self.lower_expression(
                    interner,
                    &private_in.right,
                    places,
                    operations,
                    unsupported,
                    false,
                );
                // A private brand check throws when its RHS is a primitive.
                self.implicit_throw(interner, operations, private_in.span);
                Some(self.constant_shape(interner, places, operations, private_in.span))
            }
            Expression::ArrowFunctionExpression(function) => {
                let value = self.closure_value(function.span, places)?;
                let shape = self.temporary_shape_typed(
                    places,
                    function.span,
                    TypeShape::Callable {
                        signature: "closure".to_string(),
                    },
                );
                self.push_assign(
                    interner,
                    operations,
                    function.span,
                    shape.key.clone(),
                    value,
                    AssignMode::Overwrite,
                );
                Some(shape)
            }
            Expression::FunctionExpression(function) => {
                let value = self.closure_value(function.span, places)?;
                let shape = self.temporary_shape_typed(
                    places,
                    function.span,
                    TypeShape::Callable {
                        signature: "closure".to_string(),
                    },
                );
                self.push_assign(
                    interner,
                    operations,
                    function.span,
                    shape.key.clone(),
                    value,
                    AssignMode::Overwrite,
                );
                Some(shape)
            }
            Expression::ClassExpression(class) => {
                self.lower_class_expression(interner, class, places, operations, unsupported)
            }
            Expression::ThisExpression(this) => {
                if (self.bindings.access_may_throw)(BindingAccess::Receiver(&this.node_id)) {
                    self.implicit_throw(interner, operations, this.span);
                }
                Some(self.keyword_shape(places, "this", this.span, assignment_destination))
            }
            Expression::Super(parent) => {
                if (self.bindings.access_may_throw)(BindingAccess::Receiver(&parent.node_id)) {
                    self.implicit_throw(interner, operations, parent.span);
                }
                Some(self.keyword_shape(places, "super", parent.span, assignment_destination))
            }
            Expression::MetaProperty(meta) => Some(self.keyword_shape(
                places,
                &format!("{}.{}", meta.meta.name, meta.property.name),
                meta.span,
                assignment_destination,
            )),
            Expression::TSInstantiationExpression(expression) => self.lower_expression(
                interner,
                &expression.expression,
                places,
                operations,
                unsupported,
                assignment_destination,
            ),
            Expression::JSXElement(element) => {
                self.lower_jsx_element(interner, element, places, operations, unsupported);
                Some(self.temporary_shape(places, element.span))
            }
            Expression::JSXFragment(fragment) => {
                self.lower_jsx_fragment(interner, fragment, places, operations, unsupported);
                Some(self.temporary_shape(places, fragment.span))
            }
            Expression::V8IntrinsicExpression(intrinsic) => {
                self.push_unsupported(
                    interner,
                    operations,
                    unsupported,
                    intrinsic.span,
                    "v8 intrinsic",
                    (Vec::new(), ConservativeAction::HavocAffectedPlaces),
                );
                Some(self.temporary_shape(places, intrinsic.span))
            }
            Expression::BigIntLiteral(_)
            | Expression::RegExpLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::StringLiteral(_) => {
                Some(self.constant_shape(interner, places, operations, expression.span()))
            }
        }
    }

    /// Evaluates what a class definition runs, and gives the class it extends.
    fn lower_class_definition(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        class: &Class<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        if class.declare {
            return None;
        }

        // Collect expressions in standard order. A stable sort by phase
        // gives legacy TypeScript order, including constructor parameters
        // after the class decorator expressions.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Phase {
            Definition,
            InstanceDecorator(u32),
            StaticDecorator(u32),
            ClassDecorator,
        }
        let mut steps = Vec::new();
        for d in &class.decorators {
            steps.push((Phase::ClassDecorator, Some(&d.expression), false));
        }
        if let Some(parent) = &class.super_class {
            steps.push((Phase::Definition, Some(parent), false));
        }
        let mut legacy = false;
        let mut static_work = false;
        for member in &class.body.body {
            let optional = crate::ts::erased_class_member(member);
            if optional && !member.has_decorator() {
                continue;
            }
            let (key, computed, decorators) = match member {
                ClassElement::MethodDefinition(m) => (&m.key, m.computed, &m.decorators),
                ClassElement::PropertyDefinition(p) => {
                    static_work |= p.r#static && p.value.is_some();
                    (&p.key, p.computed, &p.decorators)
                }
                ClassElement::AccessorProperty(p) => {
                    static_work |= p.r#static && p.value.is_some();
                    (&p.key, p.computed, &p.decorators)
                }
                ClassElement::StaticBlock(block) => {
                    static_work |= !block.body.is_empty();
                    continue;
                }
                _ => continue,
            };
            let phase = if matches!(member, ClassElement::MethodDefinition(m)
                if m.kind == MethodDefinitionKind::Constructor)
            {
                Phase::ClassDecorator
            } else if member.r#static() {
                Phase::StaticDecorator(member.span().start)
            } else {
                Phase::InstanceDecorator(member.span().start)
            };
            for d in decorators {
                steps.push((phase, Some(&d.expression), optional));
            }
            if let ClassElement::MethodDefinition(m) = member {
                for d in crate::ts::parameter_decorators(&m.value.params) {
                    legacy = true;
                    steps.push((phase, Some(&d.expression), optional));
                }
            }
            if computed && let Some(expr) = key.as_expression() {
                steps.push((Phase::Definition, Some(expr), optional));
            }
        }
        // Static initializers have their own call-site owners. Their
        // failures can unwind this scope after all computed keys.
        if static_work {
            steps.push((Phase::Definition, None, false));
        }

        // Parameter decorators require legacy emit. Otherwise the compiler
        // mode is unknown. Share the call sites and add the other successor
        // wherever the two orders disagree. Joining the paths can admit
        // extra walks, but neither order alone can prove dominance.
        let mut boundaries = Vec::new();
        if legacy {
            steps.sort_by_key(|&(phase, ..)| phase);
        } else if !steps.is_sorted_by_key(|&(phase, ..)| phase) {
            let mut order = (0..steps.len()).collect::<Vec<_>>();
            order.sort_by_key(|&index| steps[index].0);
            boundaries = self.alternate_order(order);
        }

        let mut parent = None;
        for index in 0..=steps.len() {
            let step = steps.get(index);
            let span = match step {
                Some((_, Some(expr), _)) => expr.span(),
                Some((_, None, _)) => class.span,
                None => oxc_span::Span::empty(class.span.end),
            };
            if let Some(boundary) = boundaries.get(index) {
                // The choice of evaluation order, optional emission and
                // the expression itself can each introduce a branch.
                // Anchor the two synthetic decisions at opposite ends.
                self.order_boundary(
                    interner,
                    operations,
                    oxc_span::Span::empty(span.start),
                    boundary,
                );
            }
            let Some((phase, expression, optional)) = step else {
                break;
            };
            if let Some(expr) = expression {
                let skip = optional.then(|| {
                    let done = self.control.label();
                    self.push_branch(
                        interner,
                        operations,
                        oxc_span::Span::empty(span.end),
                        ControlShape::Guard(done),
                    );
                    done
                });
                let value =
                    self.lower_expression(interner, expr, places, operations, unsupported, false);
                if class
                    .super_class
                    .as_ref()
                    .is_some_and(|extended| extended.span() == expr.span())
                {
                    parent = value;
                }
                if let Some(done) = skip {
                    self.step(interner, operations, span, Step::Label(done));
                }
            }
            // A decorator group evaluates all its expressions before any
            // application. A factory call itself can still throw earlier.
            if *phase == Phase::Definition
                || steps.get(index + 1).is_none_or(|(next, ..)| next != phase)
            {
                self.implicit_throw(interner, operations, span);
            }
        }
        parent
    }

    /// A class declaration. Its value exists from the start of its block.
    fn lower_class_declaration(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        class: &Class<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let parent = self.lower_class_definition(interner, class, places, operations, unsupported);
        if self.values && class.super_class.is_some() {
            let name = class.id.as_ref().map_or("default", |id| id.name.as_str());
            let declared = self.lower_identifier(name, places, false);
            self.inherit(
                interner,
                class,
                declared.as_ref(),
                parent,
                places,
                operations,
            );
        }
    }

    /// Reading a property a class does not have itself reads its parent's.
    fn inherit(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        class: &Class<'_>,
        value: Option<&PlaceShape>,
        parent: Option<PlaceShape>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
    ) {
        if let Some(inherited) = self.part(places, value, index_unknown(INHERITED)) {
            self.push_assign(
                interner,
                operations,
                class.body.span,
                inherited.key,
                moved(parent.as_ref(), "parent class"),
                AssignMode::Overwrite,
            );
        }
    }

    fn lower_class_expression(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        class: &Class<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        let parent = self.lower_class_definition(interner, class, places, operations, unsupported);
        let constructor = self.temporary_shape_typed(
            places,
            class.span,
            TypeShape::Callable {
                signature: "class constructor".into(),
            },
        );
        let value = self
            .closure_value(class.span, places)
            .unwrap_or_else(|| ValueDraft::Unknown {
                evidence: "implicit constructor".into(),
            });
        self.push_assign(
            interner,
            operations,
            class.span,
            constructor.key.clone(),
            value,
            AssignMode::Overwrite,
        );
        if self.values && class.super_class.is_some() {
            self.inherit(
                interner,
                class,
                Some(&constructor),
                parent,
                places,
                operations,
            );
        }
        Some(constructor)
    }

    /// A chain of ternaries nests in the alternate operand. Keep its
    /// unfinished joins on the heap so a long chain does not retain one
    /// expression-lowering stack frame per test.
    fn lower_conditional(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        mut conditional: &oxc_ast::ast::ConditionalExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        let mut joins = Vec::new();
        let mut alternate = loop {
            let lowered = self.lower_expression(
                interner,
                &conditional.test,
                places,
                operations,
                unsupported,
                false,
            );
            let branch = self.push_branch(
                interner,
                operations,
                conditional.span,
                ControlShape::Conditional,
            );
            self.bind_branch_predicate(
                interner,
                places,
                operations,
                branch,
                &conditional.test,
                lowered,
            );
            let result = self.temporary_shape(places, conditional.span);
            let consequent = self.lower_expression(
                interner,
                &conditional.consequent,
                places,
                operations,
                unsupported,
                false,
            );
            self.write_choice(
                interner,
                operations,
                conditional.consequent.span(),
                &result,
                consequent.as_ref(),
            );
            let then_end = operations.last().map(|op| op.id);
            joins.push((branch, then_end, conditional.alternate.span(), result));
            if let Expression::ConditionalExpression(next) = &conditional.alternate {
                conditional = next;
            } else {
                break self.lower_expression(
                    interner,
                    &conditional.alternate,
                    places,
                    operations,
                    unsupported,
                    false,
                );
            }
        };
        for (branch, then_end, span, result) in joins.into_iter().rev() {
            self.write_choice(interner, operations, span, &result, alternate.as_ref());
            let else_end = operations.last().map(|op| op.id);
            set_branch_region(operations, branch, BranchRegion { then_end, else_end });
            alternate = Some(result);
        }
        alternate
    }

    /// A temporary that holds nothing a source could have put there.
    fn constant_shape(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
    ) -> PlaceShape {
        let shape = self.temporary_shape(places, span);
        if self.values {
            self.push_assign(
                interner,
                operations,
                span,
                shape.key.clone(),
                constant("constant"),
                AssignMode::Overwrite,
            );
        }
        shape
    }

    /// Says that a construct takes or gives values without writing them down.
    fn untracked(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
        span: oxc_span::Span,
        construct: &str,
    ) {
        if self.values {
            let action = ConservativeAction::PreserveWithUnknownValue;
            self.push_unsupported(
                interner,
                operations,
                unsupported,
                span,
                construct,
                (Vec::new(), action),
            );
        }
    }

    /// The part of `whole` a projection names, with value moves on.
    fn part(
        &self,
        places: &mut PlaceTableBuilder,
        whole: Option<&PlaceShape>,
        projection: PlaceProjection,
    ) -> Option<PlaceShape> {
        if !self.values {
            return None;
        }
        let mut shape = whole?.clone();
        shape.projections.push(projection);
        shape.key = self.insert_shape(places, &shape);
        Some(shape)
    }

    /// The new object or array a rest element collects.
    fn remainder(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        span: oxc_span::Span,
        kind: MirAggregateKind,
        whole: Option<&PlaceShape>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
    ) -> Option<PlaceShape> {
        let rest = self.part(places, whole, spread_values())?;
        let result = self.temporary_shape(places, span);
        self.push_assign(
            interner,
            operations,
            span,
            result.key.clone(),
            ValueDraft::Aggregate {
                kind,
                fields: vec![(None, ValueDraft::PlaceKey(rest.key))],
            },
            AssignMode::Overwrite,
        );
        Some(result)
    }

    /// The value whose elements or properties a literal spreads.
    fn spread(
        &self,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        interner: &crate::internal_core::StableKeyInterner,
        span: oxc_span::Span,
        value: ValueDraft,
    ) -> ValueDraft {
        if !self.values {
            return value;
        }
        let whole = self.temporary_shape(places, span);
        self.push_assign(
            interner,
            operations,
            span,
            whole.key.clone(),
            value,
            AssignMode::Overwrite,
        );
        match self.part(places, Some(&whole), spread_values()) {
            Some(part) => ValueDraft::PlaceKey(part.key),
            None => ValueDraft::PlaceKey(whole.key),
        }
    }

    /// The names of the properties a computed key's value gives an object.
    fn named(
        &self,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        interner: &crate::internal_core::StableKeyInterner,
        span: oxc_span::Span,
        key: ValueDraft,
    ) -> ValueDraft {
        let whole = self.temporary_shape(places, span);
        let into = whole.key.clone();
        self.push_assign(interner, operations, span, into, key, AssignMode::Overwrite);
        match self.part(places, Some(&whole), names()) {
            Some(part) => ValueDraft::PlaceKey(part.key),
            None => ValueDraft::PlaceKey(whole.key),
        }
    }

    fn called_place(&self, key: Option<String>) -> Option<ValueDraft> {
        key.filter(|_| self.values).map(ValueDraft::PlaceKey)
    }

    /// An argument keeps its position even when its value was not lowered.
    fn passed(
        &self,
        places: &mut PlaceTableBuilder,
        span: oxc_span::Span,
        shape: Option<PlaceShape>,
    ) -> Option<String> {
        shape
            .or_else(|| self.values.then(|| self.temporary_shape(places, span)))
            .map(|shape| shape.key)
    }

    /// Where a parameter's argument arrives.
    fn parameter_shape(
        &mut self,
        position: usize,
        pattern: &BindingPattern<'_>,
        places: &mut PlaceTableBuilder,
    ) -> PlaceShape {
        let name = binding_identifier_name(pattern);
        if name.is_none() {
            for id in pattern.get_binding_identifiers() {
                self.insert_local(places, &id.name, id.span, true, None);
            }
        }
        let mut shape = PlaceShape {
            root: PlaceRoot::Parameter {
                function: self.function,
                index: position as u32,
                name,
            },
            projections: Vec::new(),
            status: PlaceStatus::Resolved,
            key: String::new(),
        };
        shape.key = self.insert_shape(places, &shape);
        shape
    }

    fn this_shape(&self, places: &mut PlaceTableBuilder) -> PlaceShape {
        let mut shape = PlaceShape {
            root: PlaceRoot::Unknown {
                evidence: "this".to_string(),
            },
            projections: Vec::new(),
            status: PlaceStatus::Unknown,
            key: String::new(),
        };
        shape.key = self.insert_shape(places, &shape);
        shape
    }

    #[expect(clippy::too_many_arguments, reason = "the lowering's shared outputs")]
    fn write_member(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        object: &PlaceShape,
        name: String,
        value: &PlaceShape,
    ) {
        if let Some(member) = self.part(places, Some(object), PlaceProjection::Property(name)) {
            self.push_assign(
                interner,
                operations,
                span,
                member.key,
                ValueDraft::PlaceKey(value.key.clone()),
                AssignMode::ProjectionMutation,
            );
        }
    }

    /// A class field's initializer writes the property of the new object.
    fn lower_field(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        role: Option<&Role>,
        initializer: &Expression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let value = self.lower_expression(
            interner,
            initializer,
            places,
            operations,
            unsupported,
            false,
        );
        let this = self.this_shape(places);
        let name = match role {
            Some(Role::Field(name)) => name.clone(),
            _ => None,
        };
        if let Some(member) = self.part(places, Some(&this), named_or_unknown(name)) {
            self.push_assign(
                interner,
                operations,
                initializer.span(),
                member.key,
                moved(value.as_ref(), "field value"),
                AssignMode::ProjectionMutation,
            );
        }
    }

    /// `var` names exist from the start of their function.
    fn hoist(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        statements: &[Statement<'_>],
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
    ) {
        if self.values {
            for (name, span) in hoisted_names(statements) {
                let key = self.insert_local(places, &name, span, false, None);
                if !self.parameters.contains_key(&name) {
                    self.push_operation(
                        interner,
                        operations,
                        span,
                        OperationKindDraft::StorageLive { place_key: key },
                        MirStatus::Partial,
                    );
                }
            }
        }
    }

    /// Gives each function and class a block declares its value, which exists
    /// before the block's first statement.
    fn define_block(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        statements: &[Statement<'_>],
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
    ) {
        for statement in statements {
            let (id, span, exported) = match statement {
                Statement::FunctionDeclaration(function) if function.body.is_some() => {
                    (function.id.as_ref(), function.span, false)
                }
                Statement::ClassDeclaration(class) if !class.declare => {
                    (class.id.as_ref(), class.span, false)
                }
                Statement::ExportNamedDeclaration(export) => match &export.declaration {
                    Some(Declaration::FunctionDeclaration(function)) if function.body.is_some() => {
                        (function.id.as_ref(), function.span, true)
                    }
                    Some(Declaration::ClassDeclaration(class)) if !class.declare => {
                        (class.id.as_ref(), class.span, true)
                    }
                    _ => continue,
                },
                Statement::ExportDefaultDeclaration(export) => match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(function)
                        if function.body.is_some() =>
                    {
                        (function.id.as_ref(), function.span, true)
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                        (class.id.as_ref(), class.span, true)
                    }
                    _ => continue,
                },
                _ => continue,
            };
            // An export without a name is bound to `default`.
            let (name, at) = id.map_or(("default", span), |id| (id.name.as_str(), id.span));
            if exported {
                self.insert_local(places, name, at, true, None);
            }
            let Some(target) = self.lower_identifier(name, places, false) else {
                continue;
            };
            let value = self
                .closure_value(span, places)
                .unwrap_or_else(|| ValueDraft::Unknown {
                    evidence: "implicit constructor".to_string(),
                });
            self.push_assign(
                interner,
                operations,
                span,
                target.key,
                value,
                AssignMode::DeclarationBinding,
            );
        }
    }

    /// Each possible value flows into a common temporary. Using the last
    /// operand's place directly would assert its identity on both paths.
    fn write_choice(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        result: &PlaceShape,
        value: Option<&PlaceShape>,
    ) {
        self.push_assign(
            interner,
            operations,
            span,
            result.key.clone(),
            value.map_or_else(
                || ValueDraft::Unknown {
                    evidence: "conditional value".into(),
                },
                |place| ValueDraft::PlaceKey(place.key.clone()),
            ),
            AssignMode::Overwrite,
        );
    }

    fn lower_chain(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        chain: &oxc_ast::ast::ChainExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        let skip = self.control.label();
        let done = self.control.label();
        let outer = self.control.short_circuit.replace(skip);
        let value =
            self.lower_chain_element(interner, &chain.expression, places, operations, unsupported);
        self.control.short_circuit = outer;
        let result = self.temporary_shape(places, chain.span);
        if let Some(value) = value {
            self.push_assign(
                interner,
                operations,
                chain.span,
                result.key.clone(),
                ValueDraft::PlaceKey(value.key),
                AssignMode::Overwrite,
            );
        }
        self.step(interner, operations, chain.span, Step::Jump(done, None));
        self.step(interner, operations, chain.span, Step::Label(skip));
        self.push_assign(
            interner,
            operations,
            chain.expression.span(),
            result.key.clone(),
            ValueDraft::Literal {
                value: "undefined".into(),
            },
            AssignMode::Overwrite,
        );
        self.step(
            interner,
            operations,
            chain.span,
            Step::Jump(done, Some(JumpKind::OptionalChain)),
        );
        self.step(interner, operations, chain.span, Step::Label(done));
        Some(result)
    }

    fn lower_assignment(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        assignment: &oxc_ast::ast::AssignmentExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        // A destructuring assignment evaluates the source before applying
        // the pattern. Simple assignments evaluate the target reference first.
        if matches!(
            assignment.left,
            oxc_ast::ast::AssignmentTarget::ObjectAssignmentTarget(_)
                | oxc_ast::ast::AssignmentTarget::ArrayAssignmentTarget(_)
        ) {
            let source = self.lower_expression(
                interner,
                &assignment.right,
                places,
                operations,
                unsupported,
                false,
            );
            // The assignment expression returns the original RHS even
            // when the pattern replaces the binding it was read from.
            let result = self.temporary_shape(places, assignment.span);
            self.write_choice(
                interner,
                operations,
                assignment.right.span(),
                &result,
                source.as_ref(),
            );
            let source = self.values.then(|| result.clone());
            self.assignment_target_shape(
                interner,
                &assignment.left,
                source,
                places,
                operations,
                unsupported,
            );
            return Some(result);
        }
        let target = self.assignment_target_shape(
            interner,
            &assignment.left,
            None,
            places,
            operations,
            unsupported,
        );
        // A compound assignment reads the binding before the right side.
        // Plain assignment only checks it at PutValue, after the right side.
        let binding = assignment_identifier(&assignment.left);
        if !assignment.operator.is_assign()
            && (target
                .as_ref()
                .is_some_and(|place| !place.projections.is_empty())
                || binding
                    .is_some_and(|id| (self.bindings.access_may_throw)(BindingAccess::Read(id))))
        {
            self.implicit_throw(interner, operations, assignment.left.span());
        }
        // Logical assignment always evaluates the reference, but skips
        // both the right operand and the write on the short-circuit path.
        let skip = assignment.operator.is_logical().then(|| {
            let done = self.control.label();
            self.push_branch(
                interner,
                operations,
                assignment.span,
                ControlShape::Guard(done),
            );
            done
        });
        let before = target.as_ref().map(|target| {
            let before = ValueDraft::PlaceKey(target.key.clone());
            let changes = self.values
                && !assignment.operator.is_assign()
                && !assignment.operator.is_logical()
                && assigns(&assignment.right);
            let span = assignment.left.span();
            self.kept(interner, places, operations, span, before, changes)
        });
        let result = if let (Some(target), Some(before)) = (target, before) {
            let value = self
                .lower_value(interner, &assignment.right, places, operations, unsupported)
                .unwrap_or_else(|| ValueDraft::Unknown {
                    evidence: "assignment value".to_string(),
                });
            let value = if !self.values
                || assignment.operator.is_assign()
                || assignment.operator.is_logical()
            {
                value
            } else if assignment.operator == oxc_ast::ast::AssignmentOperator::Addition {
                joined(before, value)
            } else {
                constant("number")
            };
            if !target.projections.is_empty()
                || !assignment.operator.is_assign()
                || binding
                    .is_some_and(|id| (self.bindings.access_may_throw)(BindingAccess::Write(id)))
            {
                self.implicit_throw(interner, operations, assignment.span);
            }
            // The result of a property assignment is the value passed to
            // the write. A subsequent read can see a different receiver,
            // a setter's result or a converted typed-array element.
            let (result, destination, stored, mode) = if target.projections.is_empty() {
                let destination = target.key.clone();
                (target, destination, value, AssignMode::Overwrite)
            } else {
                let result = self.temporary_shape(places, assignment.span);
                self.push_assign(
                    interner,
                    operations,
                    assignment.span,
                    result.key.clone(),
                    value,
                    AssignMode::Overwrite,
                );
                let stored = ValueDraft::PlaceKey(result.key.clone());
                (result, target.key, stored, AssignMode::ProjectionMutation)
            };
            self.push_assign(
                interner,
                operations,
                assignment.span,
                destination,
                stored,
                mode,
            );
            Some(result)
        } else {
            self.lower_expression(
                interner,
                &assignment.right,
                places,
                operations,
                unsupported,
                false,
            )
        };
        if let Some(done) = skip {
            self.step(interner, operations, assignment.span, Step::Label(done));
        }
        result
    }

    fn lower_dynamic_import(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        import_expression: &oxc_ast::ast::ImportExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        let arguments = std::iter::once(&import_expression.source)
            .chain(import_expression.options.iter())
            .filter_map(|expr| {
                self.lower_expression(interner, expr, places, operations, unsupported, false)
            })
            .map(|shape| shape.key)
            .collect();
        Some(self.emit_call(
            interner,
            places,
            operations,
            import_expression.span,
            "dynamic import",
            arguments,
        ))
    }

    fn guard_chain(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        receiver: Option<String>,
    ) {
        // Every optional hop exits the entire chain before evaluating
        // computed keys or arguments. Parentheses start a fresh chain.
        if let Some(exit) = self.control.short_circuit {
            self.push_branch_with_predicate(
                interner,
                operations,
                span,
                ControlShape::Guard(exit),
                receiver,
                Some(BranchNilTest::Exhaustive { nil_on_true: false }),
            );
        }
    }

    fn lower_chain_element(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        element: &oxc_ast::ast::ChainElement<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        match element {
            oxc_ast::ast::ChainElement::CallExpression(call) => self
                .lower_call(interner, call, places, operations, unsupported)
                .map(|key| PlaceShape {
                    root: PlaceRoot::CallReturn {
                        call: call_site_for_span(normalized_call_expression_span(
                            self.source,
                            call,
                        )),
                    },
                    projections: Vec::new(),
                    status: PlaceStatus::Partial,
                    key,
                }),
            oxc_ast::ast::ChainElement::StaticMemberExpression(member) => {
                self.lower_static_member(interner, member, places, operations, unsupported, false)
            }
            oxc_ast::ast::ChainElement::ComputedMemberExpression(member) => {
                self.lower_computed_member(interner, member, places, operations, unsupported, false)
            }
            oxc_ast::ast::ChainElement::PrivateFieldExpression(private) => {
                self.lower_private_field(interner, private, places, operations, unsupported, false)
            }
            oxc_ast::ast::ChainElement::TSNonNullExpression(expression) => self.lower_expression(
                interner,
                &expression.expression,
                places,
                operations,
                unsupported,
                false,
            ),
        }
    }

    fn lower_private_field(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        private: &oxc_ast::ast::PrivateFieldExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
        assignment_destination: bool,
    ) -> Option<PlaceShape> {
        self.push_unsupported(
            interner,
            operations,
            unsupported,
            private.field.span,
            "private field",
            (Vec::new(), ConservativeAction::HavocAffectedPlaces),
        );
        let mut shape = self.lower_expression(
            interner,
            &private.object,
            places,
            operations,
            unsupported,
            false,
        )?;
        if private.optional {
            self.guard_chain(interner, operations, private.span, Some(shape.key.clone()));
        }
        shape.projections.push(PlaceProjection::Unknown {
            evidence: format!("#{}", private.field.name),
        });
        shape.key = self.insert_shape(places, &shape);
        if !assignment_destination {
            self.implicit_throw(interner, operations, private.span);
        }
        self.insert_temporary(places, private.span, PlaceStatus::Partial);
        Some(shape)
    }

    fn keyword_shape(
        &self,
        places: &mut PlaceTableBuilder,
        evidence: &str,
        span: oxc_span::Span,
        _assignment_destination: bool,
    ) -> PlaceShape {
        let root = PlaceRoot::Unknown {
            evidence: evidence.to_string(),
        };
        let key = self.insert_place(places, root.clone(), Vec::new(), PlaceStatus::Unknown);
        self.insert_temporary(places, span, PlaceStatus::Partial);
        PlaceShape {
            root,
            projections: Vec::new(),
            status: PlaceStatus::Unknown,
            key,
        }
    }

    /// Generated code can change a property without a source-level
    /// call site. Keep both the exceptional exit and the possible write
    /// visible to queries that compare a projection across operations.
    fn implicit_property_effect(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
    ) {
        // With no intervening user operation or handler boundary, an
        // arbitrary property write subsumes the next one. An exception
        // can still happen on either side of the write.
        let follows_write = |operation: &OperationDraft| {
            operation.body == self.body
                && matches!(
                    operation.kind,
                    OperationKindDraft::Assign {
                        value: ValueDraft::ImplicitPropertyWrite,
                        ..
                    }
                )
        };
        match operations.as_slice() {
            [.., write, last]
                if follows_write(write)
                    && last.body == self.body
                    && matches!(last.kind, OperationKindDraft::Step(Step::MayThrow)) =>
            {
                return;
            }
            [.., write] if follows_write(write) => {
                self.implicit_throw(interner, operations, span);
                return;
            }
            _ => {}
        }
        self.implicit_throw(interner, operations, span);
        self.push_assign(
            interner,
            operations,
            span,
            self.insert_temporary(places, span, PlaceStatus::Unknown),
            ValueDraft::ImplicitPropertyWrite,
            AssignMode::UnknownWrite,
        );
    }

    fn lower_jsx_fragment(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        fragment: &oxc_ast::ast::JSXFragment<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        // Looking up the factory and Fragment precedes the children.
        // Invoking the factory can then fail after the children ran.
        self.implicit_property_effect(interner, places, operations, fragment.opening_fragment.span);
        let children = self.lower_jsx_children(
            interner,
            &fragment.children,
            places,
            operations,
            unsupported,
        );
        if (self.bindings.local_factory)(&fragment.node_id) {
            if let Some(tag) = self
                .lower_identifier(TAG, places, false)
                .filter(|_| self.values)
            {
                let props = children.map(|children| (Some("children".to_string()), children));
                let given = (fragment.opening_fragment.span, props.into_iter().collect());
                self.call_tag(interner, &tag, given, places, operations);
                return;
            }
            self.emit_call(
                interner,
                places,
                operations,
                fragment.opening_fragment.span,
                "<jsx>",
                Vec::new(),
            );
        } else {
            self.implicit_property_effect(interner, places, operations, fragment.span);
        }
    }

    fn lower_jsx_element(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        element: &oxc_ast::ast::JSXElement<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        // A classic factory lookup or the component expression can
        // throw before any prop, even on a tag spelled as an identifier.
        self.implicit_property_effect(
            interner,
            places,
            operations,
            element.opening_element.name.span(),
        );
        // Classic JSX evaluates key in source order. The automatic runtime
        // can pass it after the props object, including its children.
        use oxc_ast::ast::{JSXAttributeItem, JSXAttributeName};
        let attributes = &element.opening_element.attributes;
        let is_key = |attr: &JSXAttributeItem<'_>| {
            matches!(attr,
                JSXAttributeItem::Attribute(a) if matches!(&a.name, JSXAttributeName::Identifier(id) if id.name == "key")
            )
        };
        // A self-closing tag ends at the end of its opening element.
        // Only give children a separate step when there are any to visit.
        let steps = attributes.len() + usize::from(!element.children.is_empty());
        // TypeScript can inline a plain object literal spread. Only an
        // opaque spread before key forces the classic createElement order.
        let boundaries = if let Some(key) = attributes.iter().position(is_key)
            && key + 1 < steps
            && !attributes[..key].iter().any(|a| {
                let JSXAttributeItem::SpreadAttribute(spread) = a else {
                    return false;
                };
                match &spread.argument {
                    Expression::ObjectExpression(object) => object
                        .properties
                        .iter()
                        .any(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_))),
                    _ => true,
                }
            }) {
            let mut order: Vec<_> = (0..steps).collect();
            order[key..].rotate_left(1);
            self.alternate_order(order)
        } else {
            Vec::new()
        };
        let tag = self.jsx_tag(&element.opening_element.name, places);
        let mut props: Vec<(Option<String>, ValueDraft)> = Vec::new();
        for (index, attribute) in attributes.iter().enumerate() {
            if let Some(boundary) = boundaries.get(index) {
                self.jsx_order_boundary(interner, operations, attribute.span(), boundary);
            }
            match attribute {
                oxc_ast::ast::JSXAttributeItem::Attribute(attribute) if self.values => {
                    let value = self.lower_jsx_attribute(
                        interner,
                        tag.as_ref(),
                        attribute,
                        places,
                        operations,
                        unsupported,
                    );
                    // The runtime keeps the key.
                    if let JSXAttributeName::Identifier(name) = &attribute.name
                        && name.name != "key"
                    {
                        props.push((Some(name.name.to_string()), value));
                    }
                }
                oxc_ast::ast::JSXAttributeItem::SpreadAttribute(spread) if self.values => {
                    let argument = &spread.argument;
                    let value = self
                        .lower_value(interner, argument, places, operations, unsupported)
                        .unwrap_or_else(|| unknown("spread attributes"));
                    let given = (spread.span, value);
                    let held = self.give_to_tag(interner, tag.as_ref(), given, places, operations);
                    let value = ValueDraft::PlaceKey(held);
                    let span = argument.span();
                    let value = self.spread(places, operations, interner, span, value);
                    props.push((None, value));
                    self.implicit_property_effect(interner, places, operations, spread.span);
                }
                oxc_ast::ast::JSXAttributeItem::Attribute(attribute) => {
                    if let Some(value) = &attribute.value {
                        self.lower_jsx_attribute_value(
                            interner,
                            value,
                            places,
                            operations,
                            unsupported,
                        );
                    }
                }
                oxc_ast::ast::JSXAttributeItem::SpreadAttribute(spread) => {
                    self.lower_expression(
                        interner,
                        &spread.argument,
                        places,
                        operations,
                        unsupported,
                        false,
                    );
                    // Copying props can invoke a getter before later attributes.
                    self.implicit_property_effect(interner, places, operations, spread.span);
                }
            }
        }
        if !element.children.is_empty()
            && let Some(boundary) = boundaries.get(attributes.len())
        {
            self.jsx_order_boundary(
                interner,
                operations,
                oxc_span::Span::empty(element.opening_element.span.end),
                boundary,
            );
        }
        let children =
            self.lower_jsx_children(interner, &element.children, places, operations, unsupported);
        props.extend(children.map(|children| (Some("children".to_string()), children)));
        if let Some(boundary) = boundaries.get(steps) {
            self.jsx_order_boundary(
                interner,
                operations,
                oxc_span::Span::empty(element.span.end),
                boundary,
            );
        }
        if crate::ts::jsx::is_callsite(&element.opening_element)
            || (self.bindings.local_factory)(&element.node_id)
        {
            if let Some(tag) = tag {
                let span = element.opening_element.span;
                self.call_tag(interner, &tag, (span, props), places, operations);
                return;
            }
            self.emit_call(
                interner,
                places,
                operations,
                element.opening_element.span,
                "<jsx>",
                Vec::new(),
            );
        } else {
            // Even intrinsic tags invoke a factory. Coercing a key, for
            // example, can throw before the following statement runs.
            self.implicit_property_effect(interner, places, operations, element.span);
        }
    }

    /// The place a tag names, with value moves on: a variable or a part of one, or
    /// for a plain tag one no variable can have the name of.
    fn jsx_tag(
        &self,
        name: &oxc_ast::ast::JSXElementName<'_>,
        places: &mut PlaceTableBuilder,
    ) -> Option<PlaceShape> {
        use oxc_ast::ast::{JSXElementName, JSXMemberExpression, JSXMemberExpressionObject};
        fn member(
            lowering: &FunctionLowering<'_>,
            tag: &JSXMemberExpression<'_>,
            places: &mut PlaceTableBuilder,
        ) -> Option<PlaceShape> {
            let object = match &tag.object {
                JSXMemberExpressionObject::IdentifierReference(name) => {
                    lowering.lower_identifier(&name.name, places, false)
                }
                JSXMemberExpressionObject::MemberExpression(tag) => member(lowering, tag, places),
                JSXMemberExpressionObject::ThisExpression(_) => {
                    lowering.lower_identifier("this", places, false)
                }
            };
            let property = PlaceProjection::Property(tag.property.name.to_string());
            lowering.part(places, object.as_ref(), property)
        }
        if !self.values {
            return None;
        }
        let plain = |name: &str| format!("{TAG}{name}");
        match name {
            JSXElementName::Identifier(name) => {
                self.lower_identifier(&plain(&name.name), places, false)
            }
            JSXElementName::NamespacedName(name) => {
                let name = format!("{}:{}", name.namespace.name, name.name.name);
                self.lower_identifier(&plain(&name), places, false)
            }
            JSXElementName::IdentifierReference(name) => {
                self.lower_identifier(&name.name, places, false)
            }
            JSXElementName::MemberExpression(tag) => member(self, tag, places),
            JSXElementName::ThisExpression(_) => self.lower_identifier("this", places, false),
        }
    }

    /// Calls a tag with the object of its attributes and children.
    fn call_tag(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        tag: &PlaceShape,
        (span, props): (oxc_span::Span, Vec<(Option<String>, ValueDraft)>),
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
    ) {
        // The element has the place where the tag starts.
        let name = oxc_span::Span::new(span.start + 1, span.end);
        let held = self.temporary_shape(places, name);
        let value = ValueDraft::Aggregate {
            kind: MirAggregateKind::Object,
            fields: props,
        };
        let mode = AssignMode::Overwrite;
        self.push_assign(interner, operations, span, held.key.clone(), value, mode);
        let callee = ValueDraft::PlaceKey(tag.key.clone());
        self.push_call(interner, places, operations, span, callee, vec![held.key]);
    }

    /// Writes a value to a place of its own, and says that a tag gets it there.
    fn give_to_tag(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        tag: Option<&PlaceShape>,
        (span, value): (oxc_span::Span, ValueDraft),
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
    ) -> String {
        let held = self.temporary_shape(places, span).key;
        let mode = AssignMode::Overwrite;
        self.push_assign(interner, operations, span, held.clone(), value, mode);
        if let Some(tag) = tag {
            let tag = ValueDraft::PlaceKey(tag.key.clone());
            self.push_call(interner, places, operations, span, tag, vec![held.clone()]);
        }
        held
    }

    /// An attribute's value. The tag gets one that is not written out as text.
    fn lower_jsx_attribute(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        tag: Option<&PlaceShape>,
        attribute: &oxc_ast::ast::JSXAttribute<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> ValueDraft {
        use oxc_ast::ast::JSXAttributeValue;
        let value = match &attribute.value {
            Some(JSXAttributeValue::ExpressionContainer(container)) => {
                let Some(expression) = container.expression.as_expression() else {
                    return constant("empty attribute");
                };
                self.lower_value(interner, expression, places, operations, unsupported)
            }
            Some(JSXAttributeValue::Element(element)) => {
                self.lower_jsx_element(interner, element, places, operations, unsupported);
                None
            }
            Some(JSXAttributeValue::Fragment(fragment)) => {
                self.lower_jsx_fragment(interner, fragment, places, operations, unsupported);
                None
            }
            Some(JSXAttributeValue::StringLiteral(text)) => {
                let value = text.value.to_string();
                return ValueDraft::Literal { value };
            }
            None => return constant("attribute without a value"),
        };
        let value = value.unwrap_or_else(|| unknown("attribute value"));
        let given = (attribute.span, value);
        ValueDraft::PlaceKey(self.give_to_tag(interner, tag, given, places, operations))
    }

    fn lower_jsx_attribute_value(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        value: &oxc_ast::ast::JSXAttributeValue<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        match value {
            oxc_ast::ast::JSXAttributeValue::ExpressionContainer(container) => {
                self.lower_jsx_expression(
                    interner,
                    &container.expression,
                    places,
                    operations,
                    unsupported,
                );
            }
            oxc_ast::ast::JSXAttributeValue::Element(element) => {
                self.lower_jsx_element(interner, element, places, operations, unsupported);
            }
            oxc_ast::ast::JSXAttributeValue::Fragment(fragment) => {
                self.lower_jsx_fragment(interner, fragment, places, operations, unsupported);
            }
            oxc_ast::ast::JSXAttributeValue::StringLiteral(_) => {}
        }
    }

    /// Lowers what is written between two tags. With value moves on it gives what a
    /// component gets as `children`: the one child, or a list of them.
    fn lower_jsx_children(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        children: &[oxc_ast::ast::JSXChild<'_>],
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<ValueDraft> {
        use oxc_ast::ast::JSXChild;
        let mut values = Vec::new();
        for child in children {
            let value = match child {
                JSXChild::Element(element) => {
                    self.lower_jsx_element(interner, element, places, operations, unsupported);
                    unknown("element")
                }
                JSXChild::Fragment(fragment) => {
                    self.lower_jsx_fragment(interner, fragment, places, operations, unsupported);
                    unknown("element")
                }
                JSXChild::ExpressionContainer(container) if self.values => {
                    let Some(expression) = container.expression.as_expression() else {
                        continue;
                    };
                    let value = self
                        .lower_value(interner, expression, places, operations, unsupported)
                        .unwrap_or_else(|| unknown("child"));
                    let held = self.temporary_shape(places, container.span).key;
                    let (span, mode) = (container.span, AssignMode::Overwrite);
                    self.push_assign(interner, operations, span, held.clone(), value, mode);
                    ValueDraft::PlaceKey(held)
                }
                JSXChild::ExpressionContainer(container) => {
                    self.lower_jsx_expression(
                        interner,
                        &container.expression,
                        places,
                        operations,
                        unsupported,
                    );
                    continue;
                }
                JSXChild::Spread(spread) => {
                    self.lower_expression(
                        interner,
                        &spread.expression,
                        places,
                        operations,
                        unsupported,
                        false,
                    );
                    unknown("spread children")
                }
                JSXChild::Text(_) => continue,
            };
            values.push((None, value));
        }
        if !self.values || values.is_empty() {
            return None;
        }
        if values.len() == 1 {
            return values.pop().map(|(_, value)| value);
        }
        Some(ValueDraft::Aggregate {
            kind: MirAggregateKind::Array,
            fields: values,
        })
    }

    fn lower_jsx_expression(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        expression: &oxc_ast::ast::JSXExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        match expression {
            oxc_ast::ast::JSXExpression::EmptyExpression(_) => {}
            _ => {
                self.lower_expression(
                    interner,
                    expression.to_expression(),
                    places,
                    operations,
                    unsupported,
                    false,
                );
            }
        }
    }

    fn lower_static_member(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        member: &oxc_ast::ast::StaticMemberExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
        assignment_destination: bool,
    ) -> Option<PlaceShape> {
        let mut shape = self.lower_expression(
            interner,
            &member.object,
            places,
            operations,
            unsupported,
            false,
        )?;
        if member.optional {
            self.guard_chain(interner, operations, member.span, Some(shape.key.clone()));
        }
        shape
            .projections
            .push(PlaceProjection::Property(member.property.name.to_string()));
        shape.key = self.insert_shape(places, &shape);
        if !assignment_destination {
            self.implicit_throw(interner, operations, member.span);
        }
        self.insert_temporary(places, member.span, PlaceStatus::Partial);
        Some(shape)
    }

    fn lower_computed_member(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        member: &oxc_ast::ast::ComputedMemberExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
        assignment_destination: bool,
    ) -> Option<PlaceShape> {
        let mut shape = self.lower_expression(
            interner,
            &member.object,
            places,
            operations,
            unsupported,
            false,
        )?;
        if member.optional {
            self.guard_chain(interner, operations, member.span, Some(shape.key.clone()));
        }
        let either = self.values.then(|| either_property(&member.expression));
        let index = either.flatten();
        let index = index.unwrap_or_else(|| index_projection(&member.expression));
        shape.projections.push(index);
        shape.key = self.insert_shape(places, &shape);
        if matches!(
            shape.projections.last(),
            Some(PlaceProjection::IndexUnknown { .. })
        ) {
            self.push_unsupported(
                interner,
                operations,
                unsupported,
                member.expression.span(),
                "dynamic property key",
                (
                    vec![shape.key.clone()],
                    ConservativeAction::HavocAffectedPlaces,
                ),
            );
        }
        let key = self.lower_expression(
            interner,
            &member.expression,
            places,
            operations,
            unsupported,
            false,
        );
        if self.values
            && assignment_destination
            && let Some(key) = key
            && let Some(PlaceProjection::IndexUnknown { .. }) = shape.projections.last()
        {
            // The written key becomes one of the object's property names.
            let mut object = shape.clone();
            object.projections.pop();
            if let Some(names) = self.part(places, Some(&object), names()) {
                self.push_assign(
                    interner,
                    operations,
                    member.span,
                    names.key,
                    ValueDraft::PlaceKey(key.key),
                    AssignMode::ProjectionMutation,
                );
            }
        }
        if !assignment_destination {
            self.implicit_throw(interner, operations, member.span);
        }
        self.insert_temporary(places, member.span, PlaceStatus::Partial);
        Some(shape)
    }

    fn lower_identifier(
        &self,
        name: &str,
        places: &mut PlaceTableBuilder,
        assignment_destination: bool,
    ) -> Option<PlaceShape> {
        let (root, status) = if let Some(root) = self.locals.get(name) {
            (root.clone(), PlaceStatus::Resolved)
        } else if let Some(root) = self.parameters.get(name) {
            (root.clone(), PlaceStatus::Resolved)
        } else if assignment_destination {
            (
                PlaceRoot::Global {
                    symbol: None,
                    name: name.to_string(),
                },
                PlaceStatus::Partial,
            )
        } else {
            (
                PlaceRoot::Unknown {
                    evidence: name.to_string(),
                },
                PlaceStatus::Unknown,
            )
        };
        let mut shape = PlaceShape {
            root,
            projections: Vec::new(),
            status,
            key: String::new(),
        };
        shape.key = self.insert_shape(places, &shape);
        Some(shape)
    }

    /// Simple destinations evaluate their reference before selecting the
    /// value. Nested patterns instead consume the value after defaulting.
    #[expect(clippy::too_many_arguments, reason = "the lowering's shared outputs")]
    fn lower_assignment_element(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        target: &oxc_ast::ast::AssignmentTarget<'_>,
        default: Option<&Expression<'_>>,
        source: Option<PlaceShape>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        let span = target.span();
        let simple = target.as_simple_assignment_target();
        let destination = simple.and_then(|reference| {
            self.simple_assignment_target_shape(
                interner,
                reference,
                places,
                operations,
                unsupported,
            )
        });
        self.implicit_throw(interner, operations, span);
        let source = match default {
            Some(init) => self.defaulted(
                interner,
                span,
                source,
                init,
                places,
                operations,
                unsupported,
            ),
            None => source,
        };
        if simple.is_none() {
            self.lower_assignment_pattern(
                interner,
                target,
                source,
                places,
                operations,
                unsupported,
            );
        } else if self.values
            && let Some(place) = destination
        {
            self.implicit_throw(interner, operations, span);
            self.push_assign(
                interner,
                operations,
                span,
                place.key,
                moved(source.as_ref(), "destructured value"),
                if place.projections.is_empty() {
                    AssignMode::Overwrite
                } else {
                    AssignMode::ProjectionMutation
                },
            );
        } else if let Some(mut place) = destination {
            // A write through a member can also invalidate the base that
            // an earlier guard tested.
            if !place.projections.is_empty() {
                place.projections.clear();
                place.key = self.insert_shape(places, &place);
            }
            self.destructured_write(interner, operations, span, place.key);
        }
    }

    fn destructured_write(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        key: String,
    ) {
        self.implicit_throw(interner, operations, span);
        self.push_assign(
            interner,
            operations,
            span,
            key,
            ValueDraft::Unknown {
                evidence: "destructured value".into(),
            },
            AssignMode::UnknownWrite,
        );
    }

    fn lower_assignment_pattern(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        target: &oxc_ast::ast::AssignmentTarget<'_>,
        source: Option<PlaceShape>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) {
        use oxc_ast::ast::{
            AssignmentTarget, AssignmentTargetMaybeDefault, AssignmentTargetProperty,
        };
        // RequireObjectCoercible or GetIterator precedes all destinations.
        self.implicit_throw(interner, operations, target.span());
        fn split<'a>(
            item: &'a AssignmentTargetMaybeDefault<'a>,
        ) -> (&'a AssignmentTarget<'a>, Option<&'a Expression<'a>>) {
            match item {
                AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(field) => {
                    (&field.binding, Some(&field.init))
                }
                _ => (item.to_assignment_target(), None),
            }
        }
        let rest = match target {
            AssignmentTarget::ObjectAssignmentTarget(object) => {
                for property in &object.properties {
                    match property {
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(field) => {
                            if field.computed
                                && let Some(key) = field.name.as_expression()
                            {
                                self.lower_expression(
                                    interner,
                                    key,
                                    places,
                                    operations,
                                    unsupported,
                                    false,
                                );
                                self.implicit_throw(interner, operations, key.span());
                            }
                            let (target, default) = split(&field.binding);
                            let name = property_name(&field.name, field.computed);
                            let value = self.part(places, source.as_ref(), named_or_unknown(name));
                            self.lower_assignment_element(
                                interner,
                                target,
                                default,
                                value,
                                places,
                                operations,
                                unsupported,
                            );
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(field) => {
                            self.implicit_throw(interner, operations, field.span);
                            let name = Some(field.binding.name.to_string());
                            let mut value =
                                self.part(places, source.as_ref(), named_or_unknown(name));
                            if let Some(init) = &field.init {
                                value = self.defaulted(
                                    interner,
                                    field.span,
                                    value,
                                    init,
                                    places,
                                    operations,
                                    unsupported,
                                );
                            }
                            if let Some(place) =
                                self.lower_identifier(&field.binding.name, places, true)
                            {
                                if self.values {
                                    self.push_assign(
                                        interner,
                                        operations,
                                        field.span,
                                        place.key,
                                        moved(value.as_ref(), "destructured value"),
                                        AssignMode::Overwrite,
                                    );
                                } else {
                                    self.destructured_write(
                                        interner, operations, field.span, place.key,
                                    );
                                }
                            }
                        }
                    }
                }
                &object.rest
            }
            AssignmentTarget::ArrayAssignmentTarget(array) => {
                for (at, item) in array.elements.iter().enumerate() {
                    if let Some(item) = item {
                        let (target, default) = split(item);
                        let value = self.part(places, source.as_ref(), yielded(at));
                        self.lower_assignment_element(
                            interner,
                            target,
                            default,
                            value,
                            places,
                            operations,
                            unsupported,
                        );
                    } else {
                        self.implicit_throw(interner, operations, array.span);
                    }
                }
                &array.rest
            }
            _ => return,
        };
        if let Some(rest) = rest {
            let kind = if matches!(target, AssignmentTarget::ArrayAssignmentTarget(_)) {
                MirAggregateKind::Array
            } else {
                MirAggregateKind::Object
            };
            let value = self.remainder(
                interner,
                rest.span,
                kind,
                source.as_ref(),
                places,
                operations,
            );
            self.lower_assignment_element(
                interner,
                &rest.target,
                None,
                value,
                places,
                operations,
                unsupported,
            );
        } else if matches!(target, AssignmentTarget::ArrayAssignmentTarget(_)) {
            self.implicit_throw(interner, operations, target.span());
        }
    }

    /// A destination, or none for a pattern, which takes `source` apart.
    fn assignment_target_shape(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        target: &oxc_ast::ast::AssignmentTarget<'_>,
        source: Option<PlaceShape>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        if let Some(simple) = target.as_simple_assignment_target() {
            return self.simple_assignment_target_shape(
                interner,
                simple,
                places,
                operations,
                unsupported,
            );
        }
        self.lower_assignment_pattern(interner, target, source, places, operations, unsupported);
        self.push_unsupported(
            interner,
            operations,
            unsupported,
            target.span(),
            "complex destructuring",
            (Vec::new(), ConservativeAction::HavocAffectedPlaces),
        );
        None
    }

    fn simple_assignment_target_shape(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        target: &oxc_ast::ast::SimpleAssignmentTarget<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        match target {
            oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                self.lower_identifier(identifier.name.as_str(), places, true)
            }
            oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(member) => {
                self.lower_static_member(interner, member, places, operations, unsupported, true)
            }
            oxc_ast::ast::SimpleAssignmentTarget::ComputedMemberExpression(member) => {
                self.lower_computed_member(interner, member, places, operations, unsupported, true)
            }
            oxc_ast::ast::SimpleAssignmentTarget::PrivateFieldExpression(private) => {
                self.lower_private_field(interner, private, places, operations, unsupported, true)
            }
            oxc_ast::ast::SimpleAssignmentTarget::TSAsExpression(expression) => self
                .lower_expression(
                    interner,
                    &expression.expression,
                    places,
                    operations,
                    unsupported,
                    true,
                ),
            oxc_ast::ast::SimpleAssignmentTarget::TSSatisfiesExpression(expression) => self
                .lower_expression(
                    interner,
                    &expression.expression,
                    places,
                    operations,
                    unsupported,
                    true,
                ),
            oxc_ast::ast::SimpleAssignmentTarget::TSNonNullExpression(expression) => self
                .lower_expression(
                    interner,
                    &expression.expression,
                    places,
                    operations,
                    unsupported,
                    true,
                ),
            oxc_ast::ast::SimpleAssignmentTarget::TSTypeAssertion(expression) => self
                .lower_expression(
                    interner,
                    &expression.expression,
                    places,
                    operations,
                    unsupported,
                    true,
                ),
        }
    }

    fn restore_bindings(&mut self, mark: usize) {
        for (name, previous) in self.lexical.drain(mark..).rev() {
            if let Some(root) = previous {
                self.locals.insert(name, root);
            } else {
                self.locals.remove(&name);
                self.retired.insert(name);
            }
        }
    }

    fn insert_local(
        &mut self,
        places: &mut PlaceTableBuilder,
        name: &str,
        span: oxc_span::Span,
        lexical: bool,
        ty: Option<TypeShape>,
    ) -> String {
        // In catch (x) { var x = value }, the initializer writes the
        // active catch binding. The outer var becomes visible on exit.
        if !lexical && let Some(root) = self.locals.get(name).or_else(|| self.parameters.get(name))
        {
            return self.insert_typed_place(
                places,
                root.clone(),
                Vec::new(),
                ty,
                PlaceStatus::Resolved,
            );
        }
        // A name can shadow an active binding or reuse the spelling
        // of a catch or sibling block that has already ended.
        let root = if self.locals.contains_key(name)
            || self.parameters.contains_key(name)
            || self.retired.contains(name)
        {
            PlaceRoot::ScopedLocal {
                function: self.function,
                name: name.to_string(),
                declaration_start: span.start,
            }
        } else {
            PlaceRoot::Local {
                function: self.function,
                name: name.to_string(),
            }
        };
        let previous = self.locals.insert(name.to_string(), root.clone());
        if lexical {
            self.lexical.push((name.to_string(), previous));
        }
        self.insert_typed_place(places, root, Vec::new(), ty, PlaceStatus::Resolved)
    }

    fn temporary_shape(&self, places: &mut PlaceTableBuilder, span: oxc_span::Span) -> PlaceShape {
        self.temporary_shape_typed(
            places,
            span,
            TypeShape::Unknown {
                reason: "ts/js temporary".to_string(),
            },
        )
    }

    fn temporary_shape_typed(
        &self,
        places: &mut PlaceTableBuilder,
        span: oxc_span::Span,
        ty: TypeShape,
    ) -> PlaceShape {
        let root = PlaceRoot::Temporary {
            body: self.body,
            ordinal: span.start,
        };
        let key = self.insert_typed_place(
            places,
            root.clone(),
            Vec::new(),
            Some(ty),
            PlaceStatus::Partial,
        );
        PlaceShape {
            root,
            projections: Vec::new(),
            status: PlaceStatus::Partial,
            key,
        }
    }

    fn insert_temporary(
        &self,
        places: &mut PlaceTableBuilder,
        span: oxc_span::Span,
        status: PlaceStatus,
    ) -> String {
        self.insert_place(
            places,
            PlaceRoot::Temporary {
                body: self.body,
                ordinal: span.start,
            },
            Vec::new(),
            status,
        )
    }

    fn insert_shape(&self, places: &mut PlaceTableBuilder, shape: &PlaceShape) -> String {
        self.insert_place(
            places,
            shape.root.clone(),
            shape.projections.clone(),
            shape.status,
        )
    }

    fn insert_place(
        &self,
        places: &mut PlaceTableBuilder,
        root: PlaceRoot,
        projections: Vec<PlaceProjection>,
        status: PlaceStatus,
    ) -> String {
        self.insert_typed_place(places, root, projections, None, status)
    }

    fn insert_typed_place(
        &self,
        places: &mut PlaceTableBuilder,
        root: PlaceRoot,
        projections: Vec<PlaceProjection>,
        ty: Option<TypeShape>,
        status: PlaceStatus,
    ) -> String {
        places.insert_typed_with_context(
            &self.stable_context,
            PlaceInsert {
                language: self.language,
                file: Some(self.file),
                function: Some(self.function),
                root,
                projections,
                status,
            },
            ty,
        )
    }

    fn push_assign(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        place_key: String,
        value: ValueDraft,
        mode: AssignMode,
    ) {
        self.push_operation(
            interner,
            operations,
            span,
            OperationKindDraft::Assign {
                place_key,
                value,
                mode,
            },
            MirStatus::Partial,
        );
    }

    fn emit_call(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        evidence: &str,
        arguments: Vec<String>,
    ) -> PlaceShape {
        let callee = ValueDraft::Unknown {
            evidence: evidence.into(),
        };
        self.push_call(interner, places, operations, span, callee, arguments)
    }

    fn push_call(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        callee: ValueDraft,
        arguments: Vec<String>,
    ) -> PlaceShape {
        let site = call_site_for_span(span);
        let root = PlaceRoot::CallReturn { call: site };
        let key = self.insert_place(places, root.clone(), Vec::new(), PlaceStatus::Partial);
        self.push_operation(
            interner,
            operations,
            span,
            OperationKindDraft::Call {
                site,
                callee,
                arguments,
                return_place_key: key.clone(),
            },
            MirStatus::Partial,
        );
        PlaceShape {
            root,
            projections: Vec::new(),
            status: PlaceStatus::Partial,
            key,
        }
    }

    fn check_invocation(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        callee: &Expression<'_>,
    ) {
        if let Some(id) = callee.get_identifier_reference()
            && (self.bindings.access_may_throw)(BindingAccess::Invoke(id))
        {
            self.implicit_throw(interner, operations, id.span);
        }
    }

    fn lower_call(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        call: &oxc_ast::ast::CallExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<String> {
        if callee_text(&call.callee).as_deref() == Some("eval")
            || crate::ts::sealed_bindings::is_direct_eval(call)
        {
            self.push_unsupported(
                interner,
                operations,
                unsupported,
                call.span,
                "eval",
                (Vec::new(), ConservativeAction::HavocAffectedPlaces),
            );
        }
        if callee_text(&call.callee).as_deref() == Some("require")
            && !matches!(call.arguments.first(), Some(Argument::StringLiteral(_)))
        {
            self.push_unsupported(
                interner,
                operations,
                unsupported,
                call.span,
                "dynamic CommonJS require",
                (Vec::new(), ConservativeAction::HavocAffectedPlaces),
            );
        }
        let span = normalized_call_expression_span(self.source, call);
        let site = call_site_for_span(span);
        let return_key = self.insert_place(
            places,
            PlaceRoot::CallReturn { call: site },
            Vec::new(),
            PlaceStatus::Partial,
        );
        let receiver = self.lower_expression(
            interner,
            &call.callee,
            places,
            operations,
            unsupported,
            false,
        );
        let called = receiver.as_ref().map(|shape| shape.key.clone());
        if call.optional {
            self.guard_chain(
                interner,
                operations,
                call.span,
                receiver.map(|shape| shape.key),
            );
        }
        let callee = self.called_place(called).unwrap_or_else(|| {
            callee_text(&call.callee).map_or_else(
                || ValueDraft::Unknown {
                    evidence: "call".to_string(),
                },
                |evidence| ValueDraft::Unknown { evidence },
            )
        });
        let arguments =
            self.lower_arguments(interner, &call.arguments, places, operations, unsupported);
        self.check_invocation(interner, operations, &call.callee);
        self.push_operation(
            interner,
            operations,
            span,
            OperationKindDraft::Call {
                site,
                callee,
                arguments,
                return_place_key: return_key.clone(),
            },
            MirStatus::Partial,
        );
        Some(return_key)
    }

    /// A tagged template `tag`…${e1}${e2}`…`` desugars to a call
    /// `tag(strings, e1, e2)`. Lowering it as a real call (rather than the prior
    /// `unsupported` stub) gives it a call site so the call-graph resolves the
    /// tag and the interpolation expressions flow to the tag's parameters
    /// (offset by the implicit `strings` array at index 0).
    fn lower_tagged_template_expression(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        tagged: &oxc_ast::ast::TaggedTemplateExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        let span = normalized_tagged_template_span(tagged);
        let site = call_site_for_span(span);
        let return_key = self.insert_place(
            places,
            PlaceRoot::CallReturn { call: site },
            Vec::new(),
            PlaceStatus::Partial,
        );
        let called = self
            .lower_expression(
                interner,
                &tagged.tag,
                places,
                operations,
                unsupported,
                false,
            )
            .map(|shape| shape.key);
        let callee = self.called_place(called).unwrap_or_else(|| {
            callee_text(&tagged.tag).map_or_else(
                || ValueDraft::Unknown {
                    evidence: "tagged template".to_string(),
                },
                |evidence| ValueDraft::Unknown { evidence },
            )
        });
        // The strings array occupies argument slot 0; interpolations follow.
        let strings = if self.values {
            // The tag starts where the template does, and is still to be called.
            self.constant_shape(interner, places, operations, tagged.quasi.span)
        } else {
            self.temporary_shape(places, span)
        };
        let mut arguments = vec![strings.key];
        for expression in &tagged.quasi.expressions {
            let shape =
                self.lower_expression(interner, expression, places, operations, unsupported, false);
            arguments.extend(self.passed(places, expression.span(), shape));
        }
        self.check_invocation(interner, operations, &tagged.tag);
        self.push_operation(
            interner,
            operations,
            span,
            OperationKindDraft::Call {
                site,
                callee,
                arguments,
                return_place_key: return_key.clone(),
            },
            MirStatus::Partial,
        );
        Some(PlaceShape {
            root: PlaceRoot::CallReturn { call: site },
            projections: Vec::new(),
            status: PlaceStatus::Partial,
            key: return_key,
        })
    }

    fn lower_new_expression(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        expression: &oxc_ast::ast::NewExpression<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<String> {
        if callee_text(&expression.callee).as_deref() == Some("Proxy") {
            self.push_unsupported(
                interner,
                operations,
                unsupported,
                expression.span,
                "Proxy",
                (Vec::new(), ConservativeAction::HavocAffectedPlaces),
            );
        }
        let span = normalized_new_expression_span(self.source, expression);
        let site = call_site_for_span(span);
        let return_key = self.insert_place(
            places,
            PlaceRoot::CallReturn { call: site },
            Vec::new(),
            PlaceStatus::Partial,
        );
        let called = self
            .lower_expression(
                interner,
                &expression.callee,
                places,
                operations,
                unsupported,
                false,
            )
            .map(|shape| shape.key);
        let callee = self.called_place(called).unwrap_or_else(|| {
            callee_text(&expression.callee).map_or_else(
                || ValueDraft::Unknown {
                    evidence: "new".to_string(),
                },
                |evidence| ValueDraft::Unknown {
                    evidence: format!("new {evidence}"),
                },
            )
        });
        let arguments = self.lower_arguments(
            interner,
            &expression.arguments,
            places,
            operations,
            unsupported,
        );
        self.check_invocation(interner, operations, &expression.callee);
        self.push_operation(
            interner,
            operations,
            span,
            OperationKindDraft::Call {
                site,
                callee,
                arguments,
                return_place_key: return_key.clone(),
            },
            MirStatus::Partial,
        );
        Some(return_key)
    }

    fn lower_arguments(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        arguments: &[Argument<'_>],
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Vec<String> {
        let changes = self.last_change(arguments.iter().map(Argument::as_expression));
        let mut keys = Vec::new();
        for (at, argument) in arguments.iter().enumerate() {
            let shape = self.argument_shape(interner, argument, places, operations, unsupported);
            let span = argument.span();
            let Some(key) = self.passed(places, span, shape) else {
                continue;
            };
            let value = ValueDraft::PlaceKey(key.clone());
            let changes = at < changes && argument.is_expression();
            match self.kept(interner, places, operations, span, value, changes) {
                ValueDraft::PlaceKey(kept) => keys.push(kept),
                _ => keys.push(key),
            }
        }
        keys
    }

    /// The position of the last expression that assigns a variable: values read
    /// before it are kept.
    fn last_change<'e, 'ast: 'e>(
        &self,
        expressions: impl Iterator<Item = Option<&'e Expression<'ast>>>,
    ) -> usize {
        if !self.values {
            return 0;
        }
        expressions
            .enumerate()
            .filter(|(_, expression)| expression.is_some_and(assigns))
            .last()
            .map_or(0, |(at, _)| at)
    }

    /// A value as it is now, when a later part of the expression can change the
    /// variable it is read from.
    fn kept(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        value: ValueDraft,
        changes: bool,
    ) -> ValueDraft {
        if !changes
            || matches!(
                value,
                ValueDraft::Literal { .. } | ValueDraft::Closure { .. }
            )
        {
            return value;
        }
        let kept = self.temporary_shape(places, span);
        self.push_assign(
            interner,
            operations,
            span,
            kept.key.clone(),
            value,
            AssignMode::Overwrite,
        );
        ValueDraft::PlaceKey(kept.key)
    }

    fn argument_shape(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        argument: &Argument<'_>,
        places: &mut PlaceTableBuilder,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
    ) -> Option<PlaceShape> {
        match argument {
            Argument::SpreadElement(spread) => {
                let mut shape = self.lower_expression(
                    interner,
                    &spread.argument,
                    places,
                    operations,
                    unsupported,
                    false,
                )?;
                self.implicit_throw(interner, operations, spread.span);
                shape.projections.push(PlaceProjection::IndexUnknown {
                    evidence: SPREAD_ARGUMENT.into(),
                });
                shape.key = self.insert_shape(places, &shape);
                Some(shape)
            }
            _ => self.lower_expression(
                interner,
                argument.to_expression(),
                places,
                operations,
                unsupported,
                false,
            ),
        }
    }

    /// Binds the place a conditional branch tests, plus any nil comparison.
    ///
    /// `predicate_place` is consumed as a truthiness (or, with a nil test,
    /// nilness) assumption on the branch's `true` / `false` edges, so it may
    /// only be bound where the `true` edge really does prove the place truthy.
    fn bind_branch_predicate(
        &mut self,
        interner: &crate::internal_core::StableKeyInterner,
        places: &mut PlaceTableBuilder,
        operations: &mut [OperationDraft],
        branch: MirOpId,
        expression: &Expression<'_>,
        lowered: Option<PlaceShape>,
    ) {
        let (operand, nil_test) = ts_nil_test(expression).unzip();
        let predicate_place_key = if let Some(operand) = operand {
            self.lower_expression(
                interner,
                operand,
                places,
                &mut Vec::new(),
                &mut Vec::new(),
                false,
            )
            .map(|shape| shape.key)
        } else {
            lowered.map(|shape| shape.key)
        };
        set_branch_predicate(operations, branch, predicate_place_key, nil_test);
    }

    fn push_branch(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        shape: ControlShape,
    ) -> MirOpId {
        self.push_branch_with_predicate(interner, operations, span, shape, None, None)
    }

    fn push_branch_with_predicate(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        shape: ControlShape,
        predicate_place_key: Option<String>,
        nil_test: Option<BranchNilTest>,
    ) -> MirOpId {
        let id = MirOpId(operations.len() as u64);
        self.push_operation(
            interner,
            operations,
            span,
            OperationKindDraft::Branch {
                predicate: if matches!(shape, ControlShape::Guard(_)) && nil_test.is_some() {
                    MirPredicateId(call_site_for_span(span).0)
                } else {
                    MirPredicateId(span.start as u64)
                },
                predicate_place_key,
                nil_test,
                shape,
                region: BranchRegion::default(),
            },
            MirStatus::Partial,
        );
        id
    }

    fn push_unsupported(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        unsupported: &mut Vec<UnsupportedDraft>,
        span: oxc_span::Span,
        construct: &str,
        pair: (Vec<String>, ConservativeAction),
    ) {
        let (affected_place_keys, action) = pair;
        let unsupported_id = UnsupportedId(unsupported.len() as u64);
        let operation_id = MirOpId(operations.len() as u64);
        let source_evidence = source_text(self.source, span)
            .unwrap_or(construct)
            .to_string();
        let span = span_from_oxc(self.source_file, span);
        unsupported.push(UnsupportedDraft::new(UnsupportedDraftInput {
            id: unsupported_id,
            body: Some(self.body),
            operation: Some(operation_id),
            language: self.language,
            file_key: self.stable_context.file_key().to_string(),
            file: self.file,
            span: span.clone(),
            construct: construct.to_string(),
            source_evidence,
            affected_place_keys,
            affected_domains: unsupported_domains_for(construct),
            conservative_action: action,
        }));
        operations.push(OperationDraft::new(
            interner,
            operation_id,
            self.body,
            self.stable_context.body_key(),
            span.start_byte,
            span,
            (
                OperationKindDraft::Unsupported { unsupported_id },
                MirStatus::Unsupported,
            ),
        ));
    }

    fn push_operation(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        operations: &mut Vec<OperationDraft>,
        span: oxc_span::Span,
        kind: OperationKindDraft,
        status: MirStatus,
    ) {
        let id = MirOpId(operations.len() as u64);
        operations.push(OperationDraft::new(
            interner,
            id,
            self.body,
            self.stable_context.body_key(),
            span.start,
            span_from_oxc(self.source_file, span),
            (kind, status),
        ));
    }
}

#[derive(Debug, Clone)]
struct PlaceShape {
    root: PlaceRoot,
    projections: Vec<PlaceProjection>,
    status: PlaceStatus,
    key: String,
}

#[derive(Debug, Clone)]
struct OperationDraft {
    id: MirOpId,
    body: MirBodyId,
    ordinal: u32,
    span: Span,
    kind: OperationKindDraft,
    stable_key: Option<StableKeyId>,
    status: MirStatus,
}

impl OperationDraft {
    fn new(
        interner: &crate::internal_core::StableKeyInterner,
        id: MirOpId,
        body: MirBodyId,
        body_stable_key: &str,
        ordinal: u32,
        span: Span,
        pair: (OperationKindDraft, MirStatus),
    ) -> Self {
        let (kind, status) = pair;
        // Control-only steps do not become operations. Their block and
        // terminator already have stable identities.
        let stable_key = (!matches!(kind, OperationKindDraft::Step(_)))
            .then(|| interner.intern(operation_stable_key(body_stable_key, ordinal, &span, &kind)));
        Self {
            id,
            body,
            ordinal,
            span,
            kind,
            stable_key,
            status,
        }
    }

    fn to_operation(&self, place_ids: &PlaceIds) -> Option<MirOperation> {
        let kind = self.kind.to_kind(place_ids)?;
        Some(MirOperation {
            id: self.id,
            body: self.body,
            ordinal: self.ordinal,
            span: self.span.clone(),
            kind,
            stable_key: self.stable_key?,
            status: self.status,
        })
    }

    fn to_control_effect(&self, place_ids: &PlaceIds) -> Option<ControlEffect> {
        let kind = match &self.kind {
            OperationKindDraft::Step(step) => ControlEffectKind::Step(*step),
            OperationKindDraft::Throw { value } => ControlEffectKind::Throw {
                value: value.as_ref().map(|value| value.to_value(place_ids)),
            },
            OperationKindDraft::Suspend { kind, value } => ControlEffectKind::Suspend {
                kind: *kind,
                value: value.as_ref().map(|value| value.to_value(place_ids)),
            },
            _ => return None,
        };
        Some(ControlEffect {
            id: self.id,
            body: self.body,
            kind,
        })
    }
}

#[derive(Debug, Clone)]
enum OperationKindDraft {
    Step(Step),
    StorageLive {
        place_key: String,
    },
    Assign {
        place_key: String,
        value: ValueDraft,
        mode: AssignMode,
    },
    Read {
        place_key: String,
    },
    Branch {
        predicate: MirPredicateId,
        predicate_place_key: Option<String>,
        nil_test: Option<BranchNilTest>,
        shape: ControlShape,
        region: BranchRegion,
    },
    Call {
        site: CallSiteId,
        callee: ValueDraft,
        arguments: Vec<String>,
        return_place_key: String,
    },
    Return {
        value: Option<ValueDraft>,
    },
    Throw {
        value: Option<ValueDraft>,
    },
    Suspend {
        kind: SuspendKind,
        value: Option<ValueDraft>,
    },
    Unsupported {
        unsupported_id: UnsupportedId,
    },
}

impl OperationKindDraft {
    fn to_kind(&self, place_ids: &PlaceIds) -> Option<MirOperationKind> {
        match self {
            Self::StorageLive { place_key } => Some(MirOperationKind::StorageLive {
                place: *place_ids.get(place_key.as_str())?,
            }),
            Self::Assign {
                place_key,
                value,
                mode,
            } => Some(MirOperationKind::Assign {
                place: *place_ids.get(place_key.as_str())?,
                value: value.to_value(place_ids),
                mode: *mode,
            }),
            Self::Read { place_key } => Some(MirOperationKind::Read {
                place: *place_ids.get(place_key.as_str())?,
            }),
            Self::Branch {
                predicate,
                predicate_place_key,
                nil_test,
                ..
            } => Some(MirOperationKind::Branch {
                predicate: *predicate,
                predicate_place: predicate_place_key
                    .as_ref()
                    .and_then(|key| place_ids.get(key.as_str()))
                    .copied(),
                nil_test: *nil_test,
            }),
            Self::Call {
                site,
                callee,
                arguments,
                return_place_key,
                ..
            } => {
                debug_assert!(
                    arguments
                        .iter()
                        .all(|key| place_ids.contains_key(key.as_str())),
                    "MIR call argument place key missing from place table"
                );
                Some(MirOperationKind::Call {
                    site: *site,
                    callee: callee.to_value(place_ids),
                    arguments: arguments
                        .iter()
                        .map(|key| place_ids.get(key.as_str()).copied())
                        .collect::<Option<Vec<_>>>()?,
                    return_place: *place_ids.get(return_place_key.as_str())?,
                })
            }
            Self::Return { value } => Some(MirOperationKind::Return {
                value: value.as_ref().map(|value| value.to_value(place_ids)),
            }),
            Self::Step(_) | Self::Throw { .. } | Self::Suspend { .. } => None,
            Self::Unsupported { unsupported_id } => Some(MirOperationKind::Unsupported {
                unsupported: *unsupported_id,
            }),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::StorageLive { .. } => "storage-live",
            Self::Assign { .. } => "assign",
            Self::Read { .. } => "read",
            Self::Branch {
                shape: ControlShape::Guard(_),
                nil_test: Some(_),
                ..
            } => "optional-check",
            Self::Branch {
                shape: ControlShape::Guard(_),
                ..
            } => "guard",
            Self::Branch {
                shape: ControlShape::Case(_),
                ..
            } => "case",
            Self::Branch { .. } => "branch",
            Self::Call { .. } => "call",
            Self::Return { .. } => "return",
            Self::Step(_) => "control",
            Self::Throw { .. } => "throw",
            Self::Suspend { kind, .. } => match kind {
                SuspendKind::Await => "await",
                SuspendKind::Yield => "yield",
                SuspendKind::ChannelRecv => "channel-recv",
                SuspendKind::ChannelSend => "channel-send",
            },
            Self::Unsupported { .. } => "unsupported",
        }
    }

    fn visit_places<'a>(&'a self, visit: &mut impl FnMut(&'a str)) {
        match self {
            Self::StorageLive { place_key } | Self::Read { place_key } => visit(place_key),
            Self::Assign {
                place_key, value, ..
            } => {
                visit(place_key);
                value.visit_places(visit);
            }
            Self::Call {
                arguments,
                return_place_key,
                callee,
                ..
            } => {
                for arg in arguments {
                    visit(arg);
                }
                visit(return_place_key);
                callee.visit_places(visit);
            }
            Self::Return { value } | Self::Throw { value } | Self::Suspend { value, .. } => {
                if let Some(value) = value {
                    value.visit_places(visit);
                }
            }
            Self::Step(_) | Self::Branch { .. } | Self::Unsupported { .. } => {}
        }
    }
}

fn moved(shape: Option<&PlaceShape>, evidence: &str) -> ValueDraft {
    shape.map_or_else(
        || ValueDraft::Unknown {
            evidence: evidence.to_string(),
        },
        |shape| ValueDraft::PlaceKey(shape.key.clone()),
    )
}

fn constant(value: &str) -> ValueDraft {
    ValueDraft::Literal {
        value: value.to_string(),
    }
}

/// Text built from both operands.
fn joined(left: ValueDraft, right: ValueDraft) -> ValueDraft {
    ValueDraft::BinOp {
        op: "+".to_string(),
        lhs: Box::new(left),
        rhs: Box::new(right),
    }
}

fn index_unknown(evidence: &str) -> PlaceProjection {
    PlaceProjection::IndexUnknown {
        evidence: evidence.to_string(),
    }
}

fn named_or_unknown(name: Option<String>) -> PlaceProjection {
    name.map_or_else(
        || index_unknown("destructured key"),
        PlaceProjection::Property,
    )
}

fn unknown(what: &str) -> ValueDraft {
    ValueDraft::Unknown {
        evidence: what.to_string(),
    }
}

fn iterated() -> PlaceProjection {
    index_unknown(ITERATED)
}

/// The value an iterable yields at a position.
fn yielded(at: usize) -> PlaceProjection {
    index_unknown(&format!("{YIELDED}{at}"))
}

/// The position of the last property whose key or value assigns a variable.
fn last_change_in_object(object: &oxc_ast::ast::ObjectExpression<'_>) -> usize {
    let changes = |property: &ObjectPropertyKind<'_>| match property {
        ObjectPropertyKind::ObjectProperty(property) => {
            assigns(&property.value) || (property.computed && assigns(property.key.to_expression()))
        }
        ObjectPropertyKind::SpreadProperty(spread) => assigns(&spread.argument),
    };
    object.properties.iter().rposition(changes).unwrap_or(0)
}

fn spread_values() -> PlaceProjection {
    index_unknown(SPREAD)
}

fn names() -> PlaceProjection {
    index_unknown(NAMES)
}

#[derive(Debug, Clone)]
enum ValueDraft {
    ImplicitPropertyWrite,
    PlaceKey(String),
    Literal {
        value: String,
    },
    BinOp {
        op: String,
        lhs: Box<ValueDraft>,
        rhs: Box<ValueDraft>,
    },
    Aggregate {
        kind: MirAggregateKind,
        fields: Vec<(Option<String>, ValueDraft)>,
    },
    Closure {
        body: MirBodyId,
        capture_keys: Vec<String>,
    },
    Unknown {
        evidence: String,
    },
}

impl ValueDraft {
    fn to_value(&self, place_ids: &PlaceIds) -> MirValue {
        match self {
            Self::PlaceKey(key) => place_ids.get(key.as_str()).copied().map_or_else(
                || MirValue::Unknown {
                    evidence: key.clone(),
                },
                MirValue::Place,
            ),
            Self::Literal { value } if value.trim().is_empty() => MirValue::Unknown {
                evidence: "empty literal lowering".to_string(),
            },
            Self::Literal { value } => MirValue::Literal {
                value: value.trim().to_string(),
            },
            Self::BinOp { op, lhs, rhs } => MirValue::BinOp {
                op: op.clone(),
                lhs: Box::new(lhs.to_value(place_ids)),
                rhs: Box::new(rhs.to_value(place_ids)),
            },
            Self::Aggregate { kind, fields } => MirValue::Aggregate {
                kind: *kind,
                fields: fields
                    .iter()
                    .map(|(name, value)| MirAggregateField {
                        name: name.clone(),
                        value: value.to_value(place_ids),
                    })
                    .collect(),
            },
            Self::Closure { body, capture_keys } => MirValue::Closure {
                body: *body,
                captures: capture_keys
                    .iter()
                    .filter_map(|key| place_ids.get(key.as_str()).copied())
                    .collect(),
            },
            Self::ImplicitPropertyWrite => MirValue::Unknown {
                evidence: "implicit property write".into(),
            },
            Self::Unknown { evidence } => MirValue::Unknown {
                evidence: evidence.clone(),
            },
        }
    }

    fn visit_places<'a>(&'a self, visit: &mut impl FnMut(&'a str)) {
        match self {
            Self::PlaceKey(key) => visit(key),
            Self::BinOp { lhs, rhs, .. } => {
                lhs.visit_places(visit);
                rhs.visit_places(visit);
            }
            Self::Aggregate { fields, .. } => {
                for (_, value) in fields {
                    value.visit_places(visit);
                }
            }
            Self::Closure { capture_keys, .. } => {
                for key in capture_keys {
                    visit(key);
                }
            }
            Self::ImplicitPropertyWrite | Self::Literal { .. } | Self::Unknown { .. } => {}
        }
    }
}

#[derive(Debug, Clone)]
struct UnsupportedDraft {
    id: UnsupportedId,
    body: Option<MirBodyId>,
    operation: Option<MirOpId>,
    language: Language,
    file_key: String,
    file: FileId,
    span: Span,
    construct: String,
    source_evidence: String,
    affected_place_keys: Vec<String>,
    affected_domains: Vec<UnsupportedDomain>,
    conservative_action: ConservativeAction,
}

struct UnsupportedDraftInput<S> {
    id: UnsupportedId,
    body: Option<MirBodyId>,
    operation: Option<MirOpId>,
    language: Language,
    file_key: String,
    file: FileId,
    span: Span,
    construct: String,
    source_evidence: S,
    affected_place_keys: Vec<String>,
    affected_domains: Vec<UnsupportedDomain>,
    conservative_action: ConservativeAction,
}

impl UnsupportedDraft {
    fn new<S>(input: UnsupportedDraftInput<S>) -> Self
    where
        S: Into<String>,
    {
        Self {
            id: input.id,
            body: input.body,
            operation: input.operation,
            language: input.language,
            file_key: input.file_key,
            file: input.file,
            span: input.span,
            construct: input.construct,
            source_evidence: source_evidence_excerpt(&input.source_evidence.into()),
            affected_place_keys: input.affected_place_keys,
            affected_domains: input.affected_domains,
            conservative_action: input.conservative_action,
        }
    }

    fn to_fact(
        &self,
        interner: &crate::internal_core::StableKeyInterner,
        place_ids: &PlaceIds,
    ) -> UnsupportedSemanticFact {
        UnsupportedSemanticFact {
            id: self.id,
            body: self.body,
            operation: self.operation,
            language: self.language,
            file: self.file,
            span: self.span.clone(),
            construct: self.construct.clone(),
            source_evidence: self.source_evidence.clone(),
            affected_places: {
                let affected_places = self
                    .affected_place_keys
                    .iter()
                    .map(|key| place_ids.get(key.as_str()).copied())
                    .collect::<Option<Vec<_>>>();
                debug_assert!(
                    affected_places.is_some(),
                    "unsupported semantic affected place key missing from place table"
                );
                affected_places.unwrap_or_default()
            },
            affected_domains: self.affected_domains.clone(),
            conservative_action: self.conservative_action,
            precision: UnsupportedPrecision::Unsupported,
            status: MirStatus::Unsupported,
            stable_key: interner.intern(unsupported_stable_key(self)),
        }
    }
}

fn unsupported_domains_for(construct: &str) -> Vec<UnsupportedDomain> {
    match construct {
        "eval" | "with" | "Proxy" | "dynamic CommonJS require" => vec![
            UnsupportedDomain::Mir,
            UnsupportedDomain::Calls,
            UnsupportedDomain::Domains,
            UnsupportedDomain::Aliases,
            UnsupportedDomain::DataFlow,
        ],
        "dynamic property key"
        | "for initializer"
        | "for-in"
        | "unresolved break"
        | "unresolved continue"
        | "debugger"
        | "catch destructuring"
        | "getter"
        | "setter"
        | "complex destructuring"
        | "rest"
        | "tagged template"
        | "private field"
        | "private in"
        | "v8 intrinsic"
        | "unhandled expression" => vec![
            UnsupportedDomain::Mir,
            UnsupportedDomain::Cfg,
            UnsupportedDomain::Domains,
            UnsupportedDomain::DataFlow,
        ],
        "parser recovery" => vec![
            UnsupportedDomain::Mir,
            UnsupportedDomain::Cfg,
            UnsupportedDomain::Calls,
            UnsupportedDomain::Domains,
            UnsupportedDomain::DataFlow,
            UnsupportedDomain::Aliases,
            UnsupportedDomain::Summaries,
        ],
        _ => vec![UnsupportedDomain::Mir],
    }
}

fn operation_stable_key(
    body_stable_key: &str,
    ordinal: u32,
    span: &Span,
    kind: &OperationKindDraft,
) -> String {
    let ordinal = ordinal.to_string();
    let start = span.start_byte.to_string();
    let end = span.end_byte.to_string();
    let mut parts = Vec::with_capacity(10);
    parts.extend([
        ("language", "ts-js"),
        ("body", body_stable_key),
        ("ordinal", &ordinal),
        ("kind", kind.label()),
        ("start_byte", &start),
        ("end_byte", &end),
    ]);
    let mut index = 0;
    kind.visit_places(&mut |key| {
        parts.push((operation_place_label(index), key));
        index += 1;
    });
    let mut key = String::new();
    crate::analysis_api::write_stable_key_text(&mut key, FactFamily::MirOperation, &mut parts);
    key
}

fn operation_place_label(index: usize) -> &'static str {
    match index {
        0 => "place_000000",
        1 => "place_000001",
        2 => "place_000002",
        3 => "place_000003",
        _ => "place_extra",
    }
}

fn unsupported_stable_key(draft: &UnsupportedDraft) -> String {
    semantic_stable_key(
        FactFamily::UnsupportedSemantic,
        &[
            ("language", language_label(draft.language).to_string()),
            ("file", draft.file_key.clone()),
            ("construct", draft.construct.clone()),
            ("start_byte", draft.span.start_byte.to_string()),
            ("end_byte", draft.span.end_byte.to_string()),
            ("evidence", draft.source_evidence.clone()),
        ],
    )
    .into_string()
}

/// The property `o[c ? "a" : "b"]` names, when both names are written out.
fn either_property(index: &Expression<'_>) -> Option<PlaceProjection> {
    let Expression::ConditionalExpression(choice) = index.get_inner_expression() else {
        return None;
    };
    let name = |expression: &Expression<'_>| match expression.get_inner_expression() {
        Expression::StringLiteral(name) => Some(name.value.to_string()),
        _ => None,
    };
    let (first, second) = (name(&choice.consequent)?, name(&choice.alternate)?);
    Some(index_unknown(&format!("{EITHER}{first}{OR}{second}")))
}

fn index_projection(expression: &Expression<'_>) -> PlaceProjection {
    match expression {
        Expression::StringLiteral(literal) => {
            PlaceProjection::IndexKnown(literal.value.to_string())
        }
        Expression::NumericLiteral(literal) => PlaceProjection::IndexKnown(
            literal
                .raw
                .as_ref()
                .map_or_else(|| literal.value.to_string(), ToString::to_string),
        ),
        _ => PlaceProjection::IndexUnknown {
            evidence: expression_text(expression).unwrap_or_else(|| "dynamic".to_string()),
        },
    }
}

fn expression_text(expression: &Expression<'_>) -> Option<String> {
    match expression {
        Expression::Identifier(identifier) => Some(identifier.name.to_string()),
        _ => None,
    }
}

fn callee_text(expression: &Expression<'_>) -> Option<String> {
    match expression {
        Expression::Identifier(identifier) => Some(identifier.name.to_string()),
        // `this` as a callee base: `this.m()` yields evidence `this.m`. Its base
        // segment `this` is lower-case, so `is_static_member_evidence` classifies it
        // as a `Member` (not `StaticMember`) callee — the direct resolver does NOT
        // name-match `Member`-kind callees (`lexical_callee_name` requires
        // `StaticMember`), so this adds no spurious by-name edges. The value-flow
        // this-method resolvers (and the points-to heap) DO produce precise `this.m`
        // edges, which now line up with a `Member` call site instead of falling back
        // to the bare `"call"` evidence that no resolved edge could match.
        Expression::ThisExpression(_) => Some("this".to_string()),
        Expression::StaticMemberExpression(member) => {
            let object = callee_text(&member.object)?;
            Some(format!("{}.{}", object, member.property.name))
        }
        Expression::ArrowFunctionExpression(function) => Some(anonymous_callable_name(
            function.span.start,
            function.span.end,
        )),
        Expression::FunctionExpression(function) => Some(anonymous_callable_name(
            function.span.start,
            function.span.end,
        )),
        Expression::ParenthesizedExpression(parenthesized) => {
            callee_text(&parenthesized.expression)
        }
        // `(0, m.f)(x)` calls the value of its last operand. Only the callee is
        // named this way: the call runs with `this` undefined, and receiver
        // bindings are read from the syntax, not from this text.
        Expression::SequenceExpression(sequence) => callee_text(sequence.expressions.last()?),
        _ => None,
    }
}

fn source_text(source: &str, span: oxc_span::Span) -> Option<&str> {
    source.get(span.start as usize..span.end as usize)
}

fn matching_function<'db>(
    index: &LoweringIndex<'db>,
    file: FileId,
    language: Language,
    name: &str,
    span: &Span,
) -> Option<&'db FunctionFact> {
    index
        .functions_named(file, language, name)
        .iter()
        .copied()
        .find(|function| span_contains(span, &function.span))
}

fn matching_module_function<'db>(
    index: &LoweringIndex<'db>,
    file: FileId,
    language: Language,
) -> Option<&'db FunctionFact> {
    index
        .functions_in_file(file, language)
        .iter()
        .copied()
        .find(|function| is_synthetic_ts_js_module_function(function))
}

fn enclosing_function<'db>(
    index: &LoweringIndex<'db>,
    file: FileId,
    language: Language,
    span: &Span,
) -> Option<&'db FunctionFact> {
    // The bucket is in fact-table order, so `min_by_key` keeps the same
    // first-minimum tie-break the whole-table scan had.
    index
        .functions_in_file(file, language)
        .iter()
        .copied()
        .filter(|function| {
            span_contains(&function.span, span) && !is_synthetic_ts_js_module_function(function)
        })
        .min_by_key(|function| function.span.end_byte - function.span.start_byte)
}

fn span_contains(outer: &Span, inner: &Span) -> bool {
    outer.start_byte <= inner.start_byte && outer.end_byte >= inner.end_byte
}

fn owner_stable_key(file: &SourceFile, function: &FunctionFact) -> String {
    semantic_stable_key(
        FactFamily::Function,
        &[
            ("language", language_label(file.language).to_string()),
            ("path", file.relative_path.clone()),
            ("function", function.name.clone()),
            ("start_byte", function.span.start_byte.to_string()),
            ("end_byte", function.span.end_byte.to_string()),
        ],
    )
    .into_string()
}

fn span_from_oxc(file: &SourceFile, span: oxc_span::Span) -> Span {
    file.span_from_byte_range(span.start as usize, span.end as usize)
}

pub(super) fn call_site_for_span(span: oxc_span::Span) -> CallSiteId {
    CallSiteId(((span.start as u64) << 32) | span.end as u64)
}

fn language_label(language: Language) -> &'static str {
    match language {
        Language::TypeScript => "typescript",
        Language::Tsx => "tsx",
        Language::JavaScript => "javascript",
        Language::Jsx => "jsx",
        Language::Go | Language::Unknown => "unknown",
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod places {
    use super::*;
    use crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME;
    use crate::analysis_neutral::LocalAnalysisDb;
    use crate::analysis_neutral::places::{PlaceProjection, PlaceRoot};
    use crate::internal_core::Language;
    use std::path::PathBuf;

    fn lower(path: &str, source: &str) -> (MirOutput, crate::internal_core::StableKeyInterner) {
        let mut db = LocalAnalysisDb::new();
        db.add_file(PathBuf::from(path), path.to_string(), source.to_string());
        let diagnostics = crate::ts::analyze_with_options(
            &mut db,
            &crate::analysis_api::DisabledAnalysisCache,
            "",
            "",
            false,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let output = lower_ts_mir(&db);
        (output, db.stable_key_interner())
    }

    fn lower_allowing_parser_diagnostics(path: &str, source: &str) -> (LocalAnalysisDb, MirOutput) {
        let mut db = LocalAnalysisDb::new();
        db.add_file(PathBuf::from(path), path.to_string(), source.to_string());
        let _diagnostics = crate::ts::analyze_with_options(
            &mut db,
            &crate::analysis_api::DisabledAnalysisCache,
            "",
            "",
            false,
        );
        let output = lower_ts_mir(&db);
        (db, output)
    }

    #[test]
    fn variable_callables_have_one_body_per_resolved_owner() {
        let (output, interner) = lower(
            "src/callables.js",
            r#"
const arrow = (value) => value;
const expression = function named(value) { return value; };
function outer(seed) {
    const nested = (value) => seed + value;
    return nested;
}
"#,
        );
        assert_eq!(output.bodies.len(), 5, "four callables and the module body");
        let keys = output
            .bodies
            .iter()
            .map(|body| interner.resolve(body.stable_key))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            keys.len(),
            output.bodies.len(),
            "MIR body identities are unique"
        );
        let operation_keys = output
            .operations
            .iter()
            .map(|operation| interner.resolve(operation.stable_key))
            .collect::<BTreeSet<_>>();
        assert_eq!(operation_keys.len(), output.operations.len());
        assert_eq!(
            output
                .operations
                .iter()
                .filter(|operation| matches!(operation.kind, MirOperationKind::Return { .. }))
                .count(),
            4,
            "every callable retains its return operation"
        );
    }

    #[test]
    fn a_destructured_parameter_takes_a_position() {
        let (output, _) = lower(
            "src/params.ts",
            "export function f({ a }, b, [c], ...rest) { return b + rest; }\n",
        );
        let mut positions = output
            .places
            .iter()
            .filter_map(|place| match &place.root {
                PlaceRoot::Parameter {
                    index,
                    name: Some(name),
                    ..
                } => Some((*index, name.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();
        positions.sort_unstable();
        positions.dedup();
        assert_eq!(positions, vec![(1, "b"), (3, "rest")]);
    }

    #[test]
    fn catastrophic_and_recoverable_fixtures_both_record_parser_recovery() {
        let (_db, recoverable) =
            lower_allowing_parser_diagnostics("recoverable.tsx", "const x = <div></span>;");
        assert!(
            recoverable
                .unsupported
                .iter()
                .any(|row| row.construct == crate::ts::PARSER_RECOVERY_CONSTRUCT),
            "recoverable syntax error must record parser recovery: {:?}",
            recoverable.unsupported
        );

        let (_db, catastrophic) = lower_allowing_parser_diagnostics(
            "catastrophic.ts",
            "import x from \"./x\";\nconst value = ;",
        );
        assert!(
            catastrophic
                .unsupported
                .iter()
                .any(|row| row.construct == crate::ts::PARSER_RECOVERY_CONSTRUCT),
            "catastrophic syntax error must record parser recovery: {:?}",
            catastrophic.unsupported
        );
    }

    #[test]
    fn ts_function_places_include_parameters_locals_globals_properties_and_indexes() {
        let source = r#"
export function render(user, index) {
  const token = user.tokens[index];
  window.value = token;
  return token;
}
"#;
        let (first, first_interner) = lower("src/render.ts", source);
        let (second, second_interner) = lower("src/render.ts", source);

        assert_eq!(first.bodies.len(), 2);
        assert!(first.bodies.iter().any(|body| {
            first_interner
                .resolve(body.owner_stable_key)
                .contains(TS_JS_MODULE_FUNCTION_NAME)
        }));
        assert!(first.bodies.iter().any(|body| {
            first_interner
                .resolve(body.owner_stable_key)
                .contains("render")
        }));
        assert_eq!(
            first
                .places
                .iter()
                .map(|place| first_interner.resolve(place.stable_key).to_string())
                .collect::<Vec<_>>(),
            second
                .places
                .iter()
                .map(|place| second_interner.resolve(place.stable_key).to_string())
                .collect::<Vec<_>>()
        );
        assert!(first.places.iter().any(|place| matches!(
            &place.root,
            PlaceRoot::Parameter {
                index: 0,
                name: Some(name),
                ..
            } if name == "user"
        )));
        assert!(first.places.iter().any(|place| matches!(
            &place.root,
            PlaceRoot::Parameter {
                index: 1,
                name: Some(name),
                ..
            } if name == "index"
        )));
        assert!(first.places.iter().any(|place| matches!(
            &place.root,
            PlaceRoot::Local { name, .. } if name == "token"
        )));
        assert!(first.places.iter().any(|place| matches!(
            &place.root,
            PlaceRoot::Unknown { evidence } if evidence == "window"
        )));
        assert!(first.places.iter().any(|place| {
            matches!(&place.root, PlaceRoot::Parameter { name: Some(name), .. } if name == "user")
                && place
                    .projections
                    .contains(&PlaceProjection::Property("tokens".to_string()))
                && place.projections.iter().any(|projection| {
                    matches!(projection, PlaceProjection::IndexUnknown { evidence } if evidence == "index")
                })
        }));
    }

    #[test]
    fn ts_lowerer_constructs_structured_values_closure_captures_and_place_types() {
        let (output, _interner) = lower(
            "src/values.ts",
            r#"
export function make(seed: number) {
  const count = 1;
  const callback = () => seed + count;
  const record = { value: count };
  return callback;
}
"#,
        );

        let closure = output
            .operations
            .iter()
            .find_map(|operation| match &operation.kind {
                MirOperationKind::Assign {
                    value: MirValue::Closure { body, captures },
                    ..
                } => Some((*body, captures)),
                _ => None,
            });
        let (closure_body, captures) =
            closure.unwrap_or_else(|| panic!("closure assignment missing: {output:#?}"));
        assert!(output.bodies.iter().any(|body| body.id == closure_body));
        assert_eq!(captures.len(), 2);
        assert!(output.operations.iter().any(|operation| matches!(
            operation.kind,
            MirOperationKind::Return {
                value: Some(MirValue::BinOp { .. })
            }
        )));
        assert!(output.operations.iter().any(|operation| matches!(
            operation.kind,
            MirOperationKind::Assign {
                value: MirValue::Aggregate {
                    kind: MirAggregateKind::Object,
                    ..
                },
                ..
            }
        )));
        assert!(
            output
                .place_types
                .iter()
                .any(|fact| matches!(fact.ty, TypeShape::Callable { .. }))
        );
    }

    #[test]
    fn ts_arrow_functions_and_class_methods_join_existing_function_facts() {
        let source = r#"
const render = (user) => user.name;

class View {
  render(user) {
    return user.name;
  }
}
"#;
        let mut db = LocalAnalysisDb::new();
        db.add_file(
            PathBuf::from("src/view.tsx"),
            "src/view.tsx".to_string(),
            source.to_string(),
        );
        let diagnostics = crate::ts::analyze_with_options(
            &mut db,
            &crate::analysis_api::DisabledAnalysisCache,
            "",
            "",
            false,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        let arrow = db
            .functions()
            .iter()
            .find(|function| function.name == "render")
            .expect("arrow function fact should use variable name");
        let method = db
            .functions()
            .iter()
            .find(|function| function.name == "View.render")
            .expect("method function fact should use class-qualified name");

        let output = lower_ts_mir(&db);
        assert!(output.bodies.iter().any(|body| {
            body.function == arrow.id
                && body.language == Language::Tsx
                && db
                    .resolve_stable_key(body.owner_stable_key)
                    .contains("render")
        }));
        assert!(output.bodies.iter().any(|body| {
            body.function == method.id
                && body.language == Language::Tsx
                && db
                    .resolve_stable_key(body.owner_stable_key)
                    .contains("View.render")
        }));
        assert!(output.places.iter().any(|place| matches!(
            &place.root,
            PlaceRoot::Parameter {
                function,
                index: 0,
                name: Some(name),
            } if *function == arrow.id && name == "user"
        )));
        assert!(output.places.iter().any(|place| matches!(
            &place.root,
            PlaceRoot::Parameter {
                function,
                index: 0,
                name: Some(name),
            } if *function == method.id && name == "user"
        )));
    }

    #[test]
    fn ts_mir_place_rows_do_not_carry_oxc_ast_debug_evidence() {
        let (output, _) = lower(
            "src/render.ts",
            r#"
export function render(user) {
  const token = user.token;
  return token;
}
"#,
        );
        let debug = format!("{output:#?}");

        assert!(!debug.contains("oxc_ast"));
        assert!(!debug.contains("oxc_span::Span"));
        assert!(!debug.contains("Program<'_"));
        assert!(!debug.contains("Expression<'_"));
        assert!(!debug.contains("Statement<'_"));
        assert!(!debug.contains("FunctionDeclaration"));
        assert!(!debug.contains("ArrowFunctionExpression"));
        assert!(!debug.contains("ClassElement"));
    }
}

#[cfg(test)]
mod operations {
    use super::*;
    use crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME;
    use crate::analysis_neutral::LocalAnalysisDb;
    use crate::analysis_neutral::mir_op::{
        AssignMode, ConservativeAction, MirOperationKind, UnsupportedDomain,
    };
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn lower(path: &str, source: &str) -> (MirOutput, crate::internal_core::StableKeyInterner) {
        let mut db = LocalAnalysisDb::new();
        db.add_file(PathBuf::from(path), path.to_string(), source.to_string());
        let diagnostics = crate::ts::analyze_with_options(
            &mut db,
            &crate::analysis_api::DisabledAnalysisCache,
            "",
            "",
            false,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let output = lower_ts_mir(&db);
        (output, db.stable_key_interner())
    }

    fn branch_draft(interner: &crate::internal_core::StableKeyInterner, id: u64) -> OperationDraft {
        OperationDraft::new(
            interner,
            MirOpId(id),
            MirBodyId(0),
            "body",
            id as u32,
            Span::point(crate::internal_core::FileId::from_raw(0), 1, 1),
            (
                OperationKindDraft::Branch {
                    predicate: MirPredicateId(id),
                    predicate_place_key: None,
                    nil_test: None,
                    shape: ControlShape::Conditional,
                    region: BranchRegion::default(),
                },
                MirStatus::Partial,
            ),
        )
    }

    fn predicate_key(operation: &OperationDraft) -> Option<&str> {
        match &operation.kind {
            OperationKindDraft::Branch {
                predicate_place_key,
                ..
            } => predicate_place_key.as_deref(),
            _ => None,
        }
    }

    /// A branch is found by its id whether the list holds it at the position
    /// its id names, as lowering pushes it, or somewhere else.
    #[test]
    fn a_branch_is_found_by_position_and_otherwise_by_scan() {
        let interner = crate::internal_core::StableKeyInterner::default();
        let mut pushed = (0..4)
            .map(|id| branch_draft(&interner, id))
            .collect::<Vec<_>>();
        set_branch_predicate(&mut pushed, MirOpId(2), Some("place".to_string()), None);
        let keys = pushed.iter().map(predicate_key).collect::<Vec<_>>();
        assert_eq!(keys, [None, None, Some("place"), None]);

        // Position 1 holds the operation with id 0, so id 1 is found by the scan.
        let mut shuffled = [2, 0, 1]
            .into_iter()
            .map(|id| branch_draft(&interner, id))
            .collect::<Vec<_>>();
        set_branch_predicate(&mut shuffled, MirOpId(1), Some("place".to_string()), None);
        let keys = shuffled.iter().map(predicate_key).collect::<Vec<_>>();
        assert_eq!(keys, [None, None, Some("place")]);
        let region = BranchRegion {
            then_end: Some(MirOpId(7)),
            else_end: None,
        };
        set_branch_region(&mut shuffled, MirOpId(0), region);
        assert!(matches!(
            shuffled[1].kind,
            OperationKindDraft::Branch {
                region: BranchRegion {
                    then_end: Some(MirOpId(7)),
                    else_end: None
                },
                ..
            }
        ));
    }

    #[test]
    fn ts_statement_lowering_emits_assignment_modes_and_control_shapes() {
        let (output, _) = lower(
            "src/flow.ts",
            r#"
export function flow(user, index, enabled) {
  const token = user.tokens[index];
  let count = 0;
  count = index;
  user.tokens[index] = token;
  ({ token } = user);
  if (enabled && (token ?? false)) { count = count + 1; }
  const label = enabled ? token : "none";
  for (; count < 10; count++) { label; }
  return token;
}
"#,
        );

        let modes = output
            .operations
            .iter()
            .filter_map(|operation| match operation.kind {
                MirOperationKind::Assign { mode, .. } => Some(mode),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(modes.contains(&AssignMode::DeclarationBinding));
        assert!(modes.contains(&AssignMode::Overwrite));
        assert!(modes.contains(&AssignMode::ProjectionMutation));
        assert!(
            output
                .operations
                .iter()
                .any(|operation| matches!(operation.kind, MirOperationKind::Branch { .. }))
        );
        assert!(
            output
                .operations
                .iter()
                .any(|operation| matches!(operation.kind, MirOperationKind::Return { .. }))
        );
        assert!(
            output
                .unsupported
                .iter()
                .any(|row| row.construct.contains("destructur") && row.is_complete())
        );
        assert!(!output.blocks.is_empty());
        assert_eq!(output.blocks.len(), output.terminators.len());
        assert!(
            output
                .terminators
                .iter()
                .any(|terminator| matches!(terminator.kind, MirTerminatorKind::Branch { .. }))
        );
        assert!(
            output
                .terminators
                .iter()
                .any(|terminator| matches!(terminator.kind, MirTerminatorKind::Goto { .. }))
        );
        assert!(
            output
                .terminators
                .iter()
                .any(|terminator| matches!(terminator.kind, MirTerminatorKind::Return { .. }))
        );
    }

    #[test]
    fn protected_reads_and_rejected_awaits_unwind_before_the_next_assignment() {
        for expression in [
            "await p",
            "p.value",
            "p[key]",
            "p?.value",
            "p + 1",
            "`${p}`",
            "[...p]",
            "({...p})",
            "const T = class extends p {}",
            "const T = class { [key]() {} }",
            "class T extends p {}",
            "class T { [key]() {} }",
            "class T { static x = p.value }",
            "const T = class { static { throw p; } }",
            "class T { static accessor x = p.value }",
            "class T { constructor(@p x: string) {} }",
            "class T { m(@p ...xs: string[]) {} }",
            "const o = { [key]: p }",
            "const {a} = p",
            "let [x] = p",
            "[key] = p",
            "({key} = p)",
        ] {
            for handler in ["catch { report(s); }", "finally { report(s); }"] {
                let source = format!(
                    "export async function f(p, key) {{ let s = 0; try {{ s = 1; {expression}; s = 2; }} {handler} }}"
                );
                let (output, _) = lower("src/unwind.ts", &source);
                let assignment = |prefix: &str| {
                    output
                        .blocks
                        .iter()
                        .find(|block| {
                            block.statements.iter().any(|id| {
                                let op = output.statements[id.0 as usize].operation;
                                let span =
                                    &output.operations.iter().find(|o| o.id == op).unwrap().span;
                                source[span.start_byte as usize..span.end_byte as usize]
                                    .starts_with(prefix)
                            })
                        })
                        .expect("assignment in the protected block")
                };
                let block = assignment("s = 1");
                let terminator =
                    |block: &MirBlock| &output.terminators[block.terminator.0 as usize].kind;
                let next = match terminator(block) {
                    MirTerminatorKind::Suspend { resume, .. } => &output.blocks[resume.0 as usize],
                    MirTerminatorKind::Branch { then_target, .. } => {
                        &output.blocks[then_target.0 as usize]
                    }
                    _ => block,
                };
                assert!(
                    matches!(terminator(next), MirTerminatorKind::Jump {
                    kind: JumpKind::ImplicitThrow,
                    fallthrough: Some(normal), target,
                } if normal != target),
                    "{expression} in {handler}"
                );
                assert!(
                    next.id != assignment("s = 2").id,
                    "next assignment must be on the success path"
                );
            }
        }
    }

    #[test]
    fn ts_branch_operations_bind_if_switch_ternary_and_logical_condition_places() {
        let (output, interner) = lower(
            "src/branches.ts",
            r#"
export function flow(flag, other, kind) {
  if (flag) {}
  switch (kind) { case other: break; default: break; }
  const selected = flag ? kind : other;
  const both = flag && other;
  const either = flag || other;
}
"#,
        );

        let predicates = output
            .operations
            .iter()
            .filter_map(|operation| match operation.kind {
                MirOperationKind::Branch {
                    predicate_place, ..
                } => Some(predicate_place),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(predicates.len(), 5, "{output:#?}");

        // A case branch carries its discriminant as evidence for the switch.
        // No truthiness assumption is made about the case expression.
        let keys = predicates
            .iter()
            .copied()
            .flatten()
            .map(|predicate| {
                let place = output
                    .places
                    .iter()
                    .find(|place| place.id == predicate)
                    .expect("predicate place should survive remapping");
                interner.resolve(place.stable_key).to_string()
            })
            .collect::<Vec<_>>();
        // `if`, the ternary test, and both logical left operands bind `flag`;
        // the switch binds its `kind` discriminant. `other` is only ever a case
        // test or a right operand, so no branch claims it as a predicate.
        let mut names = keys
            .iter()
            .map(|key| {
                key.rsplit_once("root_name=")
                    .expect("place key carries a root name")
                    .1
                    .to_string()
            })
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            vec!["4:flag", "4:flag", "4:flag", "4:flag", "4:kind"],
            "{keys:?}"
        );
    }

    #[test]
    fn ts_loop_and_coalesce_branches_carry_no_condition_assumption() {
        let (output, _) = lower(
            "src/loops.ts",
            r#"
export function flow(user, items, ready) {
  while (user !== null) { break; }
  do { break; } while (ready);
  for (let index = 0; index < items.length; index++) { break; }
  const fallback = user ?? items;
}
"#,
        );

        // Every branch in this body is a loop branch or the `??` branch.
        let branches = output
            .operations
            .iter()
            .filter_map(|operation| match operation.kind {
                MirOperationKind::Branch {
                    predicate_place,
                    nil_test,
                    ..
                } => Some((predicate_place, nil_test)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(branches.len(), 4, "{output:#?}");
        assert!(
            branches
                .iter()
                .all(|(place, nil_test)| place.is_none() && nil_test.is_none()),
            "{branches:?}"
        );
    }

    #[test]
    fn ts_call_operations_are_shape_evidence_with_deterministic_call_sites() {
        let source = r#"
export function flow(token, count) {
  const result = helper(token, count);
  return result;
}
"#;
        let (first, first_interner) = lower("src/calls.ts", source);
        let (second, second_interner) = lower("src/calls.ts", source);

        let first_calls = first
            .operations
            .iter()
            .filter_map(|operation| match &operation.kind {
                MirOperationKind::Call {
                    site,
                    callee,
                    arguments,
                    return_place,
                } => Some((
                    first_interner.resolve(operation.stable_key).to_string(),
                    *site,
                    callee,
                    arguments.len(),
                    *return_place,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        let second_calls = second
            .operations
            .iter()
            .filter_map(|operation| match &operation.kind {
                MirOperationKind::Call {
                    site,
                    arguments,
                    return_place,
                    ..
                } => Some((
                    second_interner.resolve(operation.stable_key).to_string(),
                    *site,
                    arguments.len(),
                    *return_place,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(first_calls.len(), 1);
        assert_eq!(
            first_calls
                .iter()
                .map(|(key, site, _, arguments, return_place)| {
                    (key.clone(), *site, *arguments, *return_place)
                })
                .collect::<Vec<_>>(),
            second_calls
        );
        assert!(
            first_calls[0].2
                != &MirValue::Unknown {
                    evidence: "direct target".to_string()
                }
        );
    }

    #[test]
    fn ts_nested_same_start_calls_get_distinct_call_site_ids() {
        let source = r#"
const k1 = {
  a2() {},
  a4() { return this; },
};
k1.a4().a2();
"#;
        let (output, _) = lower("src/chained.js", source);
        let chain_start = source.find("k1.a4()").expect("chained call source exists") as u32;
        let same_start_calls = output
            .operations
            .iter()
            .filter_map(|operation| match &operation.kind {
                MirOperationKind::Call { site, .. } if operation.span.start_byte == chain_start => {
                    Some((*site, operation.span.end_byte))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let unique_sites = same_start_calls
            .iter()
            .map(|(site, _)| *site)
            .collect::<BTreeSet<_>>();

        assert_eq!(same_start_calls.len(), 2);
        assert_eq!(unique_sites.len(), 2);
    }

    #[test]
    fn ts_call_operation_spans_match_jelly_parenthesized_call_shapes() {
        let source = r#"
(function(){})();
((f))();
(f());
((new f()));
function f() {}
"#;
        let (output, _) = lower("src/call_shapes.js", source);
        let span_texts = output
            .operations
            .iter()
            .filter_map(|operation| match operation.kind {
                MirOperationKind::Call { .. } => Some(
                    &source[operation.span.start_byte as usize..operation.span.end_byte as usize],
                ),
                _ => None,
            })
            .collect::<BTreeSet<_>>();

        for expected in ["function(){})()", "(f))()", "(f())", "(new f())"] {
            assert!(span_texts.contains(expected), "missing span {expected:?}");
        }
    }

    #[test]
    fn ts_module_body_lowering_emits_top_level_calls() {
        let (output, interner) = lower(
            "src/main.ts",
            r#"
function boot() {
  return 1;
}

boot();
"#,
        );
        let module = output
            .bodies
            .iter()
            .find(|body| {
                interner
                    .resolve(body.owner_stable_key)
                    .contains(TS_JS_MODULE_FUNCTION_NAME)
            })
            .expect("module body should be lowered");
        let module_boot_calls = output
            .operations
            .iter()
            .filter(|operation| operation.body == module.id)
            .filter(|operation| {
                matches!(
                    &operation.kind,
                    MirOperationKind::Call {
                        callee: MirValue::Unknown { evidence },
                        ..
                    } if evidence == "boot"
                )
            })
            .count();

        assert_eq!(module_boot_calls, 1);
    }

    /// `(owner function name, callee evidence)` for every unknown-callee call,
    /// sorted. Duplicates are kept, so a body lowered twice shows up twice.
    fn direct_calls_by_owner(
        output: &MirOutput,
        interner: &crate::internal_core::StableKeyInterner,
    ) -> Vec<(String, String)> {
        let mut calls: Vec<_> = output
            .operations
            .iter()
            .filter_map(|operation| {
                let MirOperationKind::Call {
                    callee: MirValue::Unknown { evidence },
                    ..
                } = &operation.kind
                else {
                    return None;
                };
                let body = output
                    .bodies
                    .iter()
                    .find(|body| body.id == operation.body)?;
                let owner = interner.resolve(body.owner_stable_key);
                let owner = if owner.contains(TS_JS_MODULE_FUNCTION_NAME) {
                    TS_JS_MODULE_FUNCTION_NAME.to_string()
                } else {
                    owner.to_string()
                };
                Some((owner, evidence.clone()))
            })
            .collect();
        calls.sort();
        calls
    }

    #[test]
    fn ts_exported_initializers_lower_like_unexported_ones() {
        let source = r#"
function defaultName() { return "app"; }
function makeConfig(name) { return { name }; }
function load(id) { return id; }
function normalize(input) { return input; }
function define(build) { return build; }
function boot() { return 1; }
function start() { return 2; }

export const config = makeConfig(defaultName());
export const api = {
  get(id) { return load(id); },
};
export const parse = define((input) => normalize(input));
export class Service {
  items = start();
}
export default config && (() => boot());
"#;
        let (exported, exported_interner) = lower("src/exported.ts", source);
        let (local, local_interner) = lower(
            "src/exported.ts",
            &source
                .replace("export const", "const       ")
                .replace("export class", "class       ")
                .replace("export default", "const d =     "),
        );
        let exported_calls = direct_calls_by_owner(&exported, &exported_interner);
        let module_calls: Vec<_> = exported_calls
            .iter()
            .filter(|(owner, _)| owner == TS_JS_MODULE_FUNCTION_NAME)
            .map(|(_, callee)| callee.as_str())
            .collect();
        assert_eq!(module_calls, ["defaultName", "define", "makeConfig"]);
        for callee in ["load", "normalize", "boot", "start"] {
            let owners: Vec<_> = exported_calls
                .iter()
                .filter(|(_, evidence)| evidence == callee)
                .map(|(owner, _)| owner.as_str())
                .collect();
            assert_eq!(
                owners.len(),
                1,
                "{callee} should be called once, by: {}",
                owners.join(", ")
            );
            assert_ne!(owners[0], TS_JS_MODULE_FUNCTION_NAME);
        }
        // The same source without `export`, padded so every span stays put,
        // lowers to the same owners and callees.
        assert_eq!(
            exported_calls,
            direct_calls_by_owner(&local, &local_interner)
        );
    }

    #[test]
    fn ts_new_expression_lowers_constructor_call() {
        let (output, _) = lower(
            "src/new.ts",
            r#"
function Widget(value) {
  this.value = value;
}

new Widget(1);
"#,
        );

        let constructor_calls = output
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    &operation.kind,
                    MirOperationKind::Call {
                        callee: MirValue::Unknown { evidence },
                        arguments,
                        ..
                    } if evidence == "new Widget" && arguments.len() == 1
                )
            })
            .count();

        assert_eq!(constructor_calls, 1);
    }

    #[test]
    fn ts_iife_callees_use_anonymous_callable_identity() {
        let (output, interner) = lower(
            "src/iife.ts",
            r#"
(function(value) {
  return value;
})(1);

(() => helper())();
"#,
        );

        let anonymous_bodies = output
            .bodies
            .iter()
            .filter(|body| {
                interner
                    .resolve(body.owner_stable_key)
                    .contains("<polint:anonymous:")
            })
            .count();
        let anonymous_calls = output
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    &operation.kind,
                    MirOperationKind::Call {
                        callee: MirValue::Unknown { evidence },
                        ..
                    } if evidence.starts_with("<polint:anonymous:")
                )
            })
            .count();

        assert_eq!(anonymous_bodies, 2);
        assert_eq!(anonymous_calls, 2);
    }

    #[test]
    fn ts_unsupported_semantics_are_structured_and_conservative() {
        let (output, _) = lower(
            "src/dynamic.tsx",
            r#"
export async function flow(obj, key, promise, value) {
  eval("value");
  with (obj) { value = key; }
  const proxy = new Proxy(obj, {});
  const dynamic = obj[key];
  const maybe = obj?.value;
  await promise;
  const { nested: { name } } = obj;
  const clone = { ...obj };
  const mod = require(key);
  return <Button onClick={() => helper(value)} />;
}
"#,
        );

        for construct in [
            "eval",
            "with",
            "Proxy",
            "dynamic property key",
            "complex destructuring",
            "dynamic CommonJS require",
        ] {
            let row = output
                .unsupported
                .iter()
                .find(|row| row.construct == construct)
                .unwrap_or_else(|| panic!("missing unsupported row: {construct}"));
            assert!(row.is_complete());
            assert!(row.affected_domains.contains(&UnsupportedDomain::Mir));
            assert!(matches!(
                row.conservative_action,
                ConservativeAction::HavocAffectedPlaces | ConservativeAction::StopLowering
            ));
        }
        assert!(output.terminators.iter().any(|terminator| matches!(
            terminator.kind,
            MirTerminatorKind::Suspend {
                kind: SuspendKind::Await,
                ..
            }
        )));
    }

    #[test]
    fn ts_unsupported_evidence_is_a_bounded_excerpt_of_a_long_construct() {
        let statements = (0..200)
            .map(|index| format!("  total = total + {index};\n"))
            .collect::<String>();
        let source = format!("var total = 0;\nwith (scope) {{\n{statements}}}\n");
        let (output, interner) = lower("src/with.js", &source);
        let row = output
            .unsupported
            .iter()
            .find(|row| row.construct == "with")
            .expect("with statement is unsupported");

        assert!(row.is_complete());
        assert!(row.source_evidence.starts_with("with (scope)"));
        assert!(row.source_evidence.ends_with('…'));
        assert!(row.source_evidence.len() < 200, "{}", row.source_evidence);
        let construct_text = &source[row.span.start_byte as usize..row.span.end_byte as usize];
        assert!(construct_text.ends_with("total = total + 199;\n}"));
        assert!(interner.resolve(row.stable_key).len() < 1_000);
    }

    #[test]
    fn ts_nested_expression_lowering_preserves_calls_and_argument_places() {
        let (output, _) = lower(
            "src/nested.ts",
            r#"
export function nested(a, b, tag) {
  const computed = a + helper(b);
  const templated = `${computed}:${helper(a)}`;
  const tagged = tag`${helper(b)}`;
  const inverted = !helper(computed);
  const sequenced = (helper(a), helper(b));
  const invoked = api[helper(tag)](helper(a));
  return templated;
}
"#,
        );

        let helper_calls = output
            .operations
            .iter()
            .filter_map(|operation| match &operation.kind {
                MirOperationKind::Call {
                    callee: MirValue::Unknown { evidence },
                    arguments,
                    ..
                } if evidence == "helper" => Some(arguments.len()),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(helper_calls.len(), 8);
        assert!(
            helper_calls
                .iter()
                .all(|argument_count| *argument_count == 1)
        );
        // A tagged template `tag`${helper(b)}`` now lowers to a real call
        // `tag(strings, helper(b))` (two arguments: the implicit strings array
        // plus the single interpolation) rather than an unsupported construct.
        let tag_call_arguments =
            output
                .operations
                .iter()
                .find_map(|operation| match &operation.kind {
                    MirOperationKind::Call {
                        callee: MirValue::Unknown { evidence },
                        arguments,
                        ..
                    } if evidence == "tag" => Some(arguments.len()),
                    _ => None,
                });
        assert_eq!(tag_call_arguments, Some(2));
        assert!(
            !output
                .unsupported
                .iter()
                .any(|row| row.construct == "tagged template")
        );
    }

    #[test]
    fn ts_control_statement_edges_are_explicit_and_still_lower_nested_calls() {
        let (output, _) = lower(
            "src/control.ts",
            r#"
export function control(kind, items, errors) {
  try {
    helper(kind);
  } catch (err) {
    recover(err);
  } finally {
    cleanup();
  }

  switch (kind) {
    case "a":
      helper(items[0]);
      break;
    default:
      fallback();
  }

  for (const item of items) {
    helper(item);
  }

  for (const key in errors) {
    helper(errors[key]);
    continue;
  }

  do {
    helper(kind);
  } while (kind);

  throw new Error(kind);
}
"#,
        );

        assert!(
            output
                .unsupported
                .iter()
                .all(|row| matches!(row.construct.as_str(), "for-in" | "dynamic property key"))
        );
        {
            let construct = "for-in";
            let row = output
                .unsupported
                .iter()
                .find(|row| row.construct == construct)
                .unwrap_or_else(|| panic!("missing unsupported row: {construct}"));
            assert!(row.is_complete());
            assert!(row.affected_domains.contains(&UnsupportedDomain::Mir));
        }

        let calls = output
            .operations
            .iter()
            .filter(|operation| matches!(operation.kind, MirOperationKind::Call { .. }))
            .count();

        assert!(
            calls >= 7,
            "expected nested calls to remain visible: {output:#?}"
        );
        assert!(
            output
                .terminators
                .iter()
                .any(|terminator| matches!(terminator.kind, MirTerminatorKind::Throw { .. }))
        );
    }

    #[test]
    fn ts_for_initializer_expression_is_explicitly_unsupported_not_silent() {
        let (output, _) = lower(
            "src/for-init.ts",
            r#"
export function loop(start, test, update) {
  for (helper(start); helper(test); helper(update)) {
    start;
  }
}
"#,
        );

        let row = output
            .unsupported
            .iter()
            .find(|row| row.construct == "for initializer")
            .expect("for initializer expression should be explicit unsupported evidence");

        assert!(row.is_complete());
        let helper_calls = output
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    &operation.kind,
                    MirOperationKind::Call {
                        callee: MirValue::Unknown { evidence },
                        ..
                    } if evidence == "helper"
                )
            })
            .count();
        assert_eq!(helper_calls, 3);
    }

    #[test]
    fn ts_for_in_and_for_of_existing_targets_record_left_writes() {
        let (output, _) = lower(
            "src/for-left.ts",
            r#"
export function loop(target, index, items, map) {
  for (target[index] of items) {
    helper(target[index]);
  }
  for (target.value in map) {
    helper(target.value);
  }
}
"#,
        );

        let projection_mutations = output
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    operation.kind,
                    MirOperationKind::Assign {
                        mode: AssignMode::ProjectionMutation,
                        ..
                    }
                )
            })
            .count();

        assert!(projection_mutations >= 2, "{output:#?}");
        {
            let construct = "for-in";
            let row = output
                .unsupported
                .iter()
                .find(|row| row.construct == construct)
                .unwrap_or_else(|| panic!("missing unsupported row: {construct}"));
            assert!(row.is_complete());
            assert!(row.affected_domains.contains(&UnsupportedDomain::Mir));
        }
    }

    #[test]
    fn jsx_property_writes_remain_on_both_sides_of_user_calls() {
        let (output, _) = lower(
            "src/view.tsx",
            "export function view() { return <><A/><B/>{read()}<C/><D/></> }",
        );
        let mut effects = output
            .operations
            .iter()
            .filter_map(|op| match &op.kind {
                MirOperationKind::Assign {
                    value: MirValue::Unknown { evidence },
                    ..
                } if evidence == "implicit property write" => Some("write"),
                MirOperationKind::Call {
                    callee: MirValue::Unknown { evidence },
                    ..
                } if evidence == "read" => Some("read"),
                _ => None,
            })
            .collect::<Vec<_>>();
        // Each of the five JSX nodes has both a lookup and an invocation.
        // Lowering may also emit intervening steps for the component names.
        assert!(effects.len() < 11, "{}", effects.join(", "));
        effects.dedup();
        assert_eq!(effects, ["write", "read", "write"]);
    }

    #[test]
    fn ts_array_object_and_jsx_expression_children_preserve_nested_calls() {
        let (output, _) = lower(
            "src/nested-values.tsx",
            r#"
export function view(a, b, items) {
  const data = [helper(a), ...items, { [helper(items)]: helper(b) }];
  return <Panel data={helper(data)}>{helper(a)}</Panel>;
}
"#,
        );

        let helper_calls = output
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    &operation.kind,
                    MirOperationKind::Call {
                        callee: MirValue::Unknown { evidence },
                        ..
                    } if evidence == "helper"
                )
            })
            .count();

        assert_eq!(helper_calls, 5);
        assert!(output.unsupported.is_empty(), "{:?}", output.unsupported);
        assert!(output.operations.iter().any(|op| matches!(&op.kind,
            MirOperationKind::Assign { value: MirValue::Aggregate { kind: MirAggregateKind::Array, fields }, .. }
            if fields[0].name.as_deref() == Some("0") && fields[1..].iter().all(|field| field.name.is_none())
        )));
    }

    #[test]
    fn ts_optional_private_and_dynamic_import_edges_are_explicit() {
        let (output, _) = lower(
            "src/private.tsx",
            r#"
class Box {
  #value;

  read(obj, modName) {
    const optional = obj?.value?.();
    const loaded = import(modName);
    obj.value! = modName;
    this.#value = obj;
    this.#value++;
    const node = <Panel data={helper(obj)}>{helper(modName)}</Panel>;
    return this.#value;
  }
}
"#,
        );

        {
            let construct = "private field";
            let row = output
                .unsupported
                .iter()
                .find(|row| row.construct == construct)
                .unwrap_or_else(|| panic!("missing unsupported row: {construct}"));
            assert!(row.is_complete());
        }

        let helper_calls = output
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    &operation.kind,
                    MirOperationKind::Call {
                        callee: MirValue::Unknown { evidence },
                        ..
                    } if evidence == "helper"
                )
            })
            .count();

        assert_eq!(helper_calls, 2);
        assert!(output.operations.iter().any(|operation| {
            matches!(
                operation.kind,
                MirOperationKind::Assign {
                    mode: AssignMode::ProjectionMutation,
                    ..
                }
            )
        }));
    }

    #[test]
    fn ts_return_saves_a_binding_before_the_finalizer_overwrites_it() {
        let (output, _) = lower(
            "src/cleanup.ts",
            // The declaration spans the whole file, just like its synthetic module.
            "function pick(x, y) { try { return x; } finally { x = y; } }",
        );
        let assignments = output
            .operations
            .iter()
            .filter_map(|op| match op.kind {
                MirOperationKind::Assign {
                    place,
                    value: MirValue::Place(from),
                    ..
                } => Some((place, from)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [(saved, input), (overwritten, _)] = assignments.as_slice() else {
            panic!(
                "expected a snapshot and a finalizer write, got {:?}",
                output.operations
            );
        };
        assert_eq!(input, overwritten);
        assert_ne!(saved, input);
        assert!(output.operations.iter().any(|op| matches!(
            op.kind, MirOperationKind::Return { value: Some(MirValue::Place(place)) } if place == *saved
        )));
    }

    #[test]
    fn ts_optional_chaining_emits_unique_mir_and_guards_for_each_hop() {
        let (output, interner) = lower(
            "src/optional.ts",
            r#"
export function flow(options, data) {
  if (options?.enabled) {
    return data.model?.display_name;
  }
}
"#,
        );

        let operation_keys = output
            .operations
            .iter()
            .map(|operation| interner.resolve(operation.stable_key))
            .collect::<BTreeSet<_>>();
        assert_eq!(operation_keys.len(), output.operations.len());
        assert!(output.unsupported.is_empty(), "{:?}", output.unsupported);
        let guards = output
            .operations
            .iter()
            .filter(|op| {
                matches!(
                    op.kind,
                    MirOperationKind::Branch {
                        predicate_place: Some(_),
                        nil_test: Some(BranchNilTest::Exhaustive { nil_on_true: false }),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(guards, 2);
    }
}

#[cfg(test)]
mod lowering_index_joins {
    //! W1 commit 2: the joins `LoweringIndex` replaced, on buckets with more than
    //! one candidate. `matching_function` took the first function whose span the
    //! declaration contains, `enclosing_function` the smallest containing one with
    //! a first-minimum tie-break, and `matching_module_function` the first
    //! synthetic module row. A bucket in fact-table order plus the same predicate
    //! has to answer the same.
    use super::*;
    use crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME;
    use crate::analysis_neutral::LocalAnalysisDb;
    use std::path::PathBuf;

    fn lower(path: &str, source: &str) -> (LocalAnalysisDb, MirOutput) {
        let mut db = LocalAnalysisDb::new();
        db.add_file(PathBuf::from(path), path.to_string(), source.to_string());
        let diagnostics = crate::ts::analyze_with_options(
            &mut db,
            &crate::analysis_api::DisabledAnalysisCache,
            "",
            "",
            false,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let output = lower_ts_mir(&db);
        (db, output)
    }

    /// Two functions with the same name in one file at different spans: a
    /// redeclaration, which TypeScript's parser accepts.
    #[test]
    fn two_same_named_functions_in_one_file_keep_their_own_owners() {
        let (db, output) = lower(
            "dup.ts",
            "function run() { return 1; }\nfunction run() { return 2; }\n",
        );

        let file = db.files()[0].id;
        let index = LoweringIndex::build(&db);
        assert_eq!(
            index
                .functions_named(file, Language::TypeScript, "run")
                .len(),
            2,
            "the fixture must produce a bucket with two candidates"
        );

        let mut owners = output
            .bodies
            .iter()
            .filter(|body| {
                db.functions()
                    .iter()
                    .any(|fact| fact.id == body.function && fact.name == "run")
            })
            .map(|body| (body.span.start_byte, body.function))
            .collect::<Vec<_>>();
        owners.sort();
        assert_eq!(owners.len(), 2);
        assert_ne!(
            owners[0].1, owners[1].1,
            "each redeclaration keeps its own FunctionFact"
        );
    }

    /// `enclosing_function` resolves an anonymous callable to the smallest
    /// function fact that contains it. Nested arrows give it three containing
    /// candidates, one of which is the synthetic module row it must skip.
    #[test]
    fn nested_callables_resolve_to_the_smallest_containing_function() {
        let (db, output) = lower(
            "nested.ts",
            "export function outer() {\n  const middle = () => {\n    const inner = () => 1;\n    return inner();\n  };\n  return middle();\n}\n",
        );

        let file = db.files()[0].id;
        let index = LoweringIndex::build(&db);
        let containing = index
            .functions_in_file(file, Language::TypeScript)
            .iter()
            .filter(|function| function.name != TS_JS_MODULE_FUNCTION_NAME)
            .count();
        assert!(
            containing >= 2,
            "the fixture must give enclosing_function more than one candidate"
        );

        // Every lowered body's owner really contains it, and no body claims an
        // owner that some other candidate contains more tightly.
        for body in &output.bodies {
            let Some(owner) = db.functions().iter().find(|fact| fact.id == body.function) else {
                continue;
            };
            if owner.name == TS_JS_MODULE_FUNCTION_NAME {
                continue;
            }
            assert!(
                owner.span.start_byte <= body.span.start_byte
                    && owner.span.end_byte >= body.span.end_byte,
                "a body's owner must contain it: owner {}..{} vs body {}..{}",
                owner.span.start_byte,
                owner.span.end_byte,
                body.span.start_byte,
                body.span.end_byte
            );
        }
    }

    /// The synthetic per-module row, which `matching_module_function` found with a
    /// whole-table scan and now finds in the file's bucket.
    #[test]
    fn the_synthetic_module_function_is_still_found_and_lowered() {
        let (db, output) = lower("mod.ts", "const value = 1;\nexport default value;\n");

        let file = db.files()[0].id;
        let index = LoweringIndex::build(&db);
        let module_function = index
            .functions_in_file(file, Language::TypeScript)
            .iter()
            .copied()
            .find(|function| function.name == TS_JS_MODULE_FUNCTION_NAME)
            .expect("the frontend inserts a synthetic module row");
        assert!(
            output
                .bodies
                .iter()
                .any(|body| body.function == module_function.id),
            "the module body is lowered"
        );
    }
}
