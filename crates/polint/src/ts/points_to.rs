//! TypeScript/JavaScript field-sensitive points-to projection for the unified solver.
//!
//! This module owns the frontend-specific projection from semantic-graph constraints
//! to Andersen constraints and the derived indirect-call edges.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::analysis_neutral::AnalysisHost;

use crate::analysis_api::{FactFamily, stable_key_from_parts, stable_key_text_from_parts};
use crate::analysis_neutral::ids::{
    DerivedEdgeId, ObjectTokenId, PointsToConstraintId, PtVarId, SemanticNodeId,
};
use crate::analysis_neutral::points_to::facts::{
    PointsToBudgetStatus, PointsToConstraintFact, PointsToConstraintKind, PointsToPrecision,
    PointsToSetFact, PointsToStatus,
};
use crate::analysis_neutral::points_to::solver::{
    PointsToCall, PointsToCallInputs, PointsToSignature, PointsToSolveResult, SignaturePlace,
    solve_points_to_logged,
};
use crate::analysis_neutral::points_to::tiers::{Assumption, EdgeClaim, Inflow, InflowSet};
use crate::analysis_neutral::semantic_graph::constraints::{
    ConstraintFact, ConstraintKind, Invocable, invocations, outside_read_only,
};
use crate::analysis_neutral::semantic_graph::facts::NodeKind;
use crate::analysis_neutral::solver::budget::{BudgetStatus, SolverBudget};
use crate::analysis_neutral::solver::facts::DerivedEdgeFact;
use crate::analysis_neutral::solver::provenance::{ContributingFact, DerivedEdgeProvenance};
use crate::internal_core::StableKeyId;
use rayon::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsPointsToCallsite {
    caller_node: SemanticNodeId,
    callsite_node: SemanticNodeId,
    callsite_stable_key: StableKeyId,
    constraint_stable_key: StableKeyId,
    precision: PointsToPrecision,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TsPointsToInputs {
    constraints: Vec<ConstraintFact>,
    callable_objects: BTreeMap<ObjectTokenId, (SemanticNodeId, StableKeyId)>,
    callsites: Vec<TsPointsToCallsite>,
    /// The parameter, rest, `this` and return places of each function, keyed
    /// by the function's object.
    signatures: BTreeMap<ObjectTokenId, PointsToSignature>,
    /// How each function can be invoked, and how each call site invokes, by
    /// node; see [`invocations`].
    invocations: BTreeMap<SemanticNodeId, Invocable>,
    /// The objects no code outside the package can write; see
    /// [`outside_read_only`].
    outside_read_only: BTreeSet<ObjectTokenId>,
}

impl TsPointsToInputs {
    pub fn from_db(db: &impl AnalysisHost) -> Self {
        let mut function_node_by_id = foldhash::HashMap::default();
        let mut callsite_node_by_id = foldhash::HashMap::default();
        let mut callable_objects = BTreeMap::new();
        for node in db.semantic_nodes() {
            match node.kind {
                NodeKind::Function(function) => {
                    function_node_by_id.insert(function, node.id);
                    callable_objects.insert(object_for_node(node.id), (node.id, node.stable_key));
                }
                NodeKind::Callsite(site) => {
                    callsite_node_by_id.insert(site, (node.id, node.stable_key));
                }
                _ => {}
            }
        }
        let by_callsite = callsite_constraint_info(db.semantic_constraints());
        let callsites = db
            .call_sites()
            .iter()
            .filter(|site| site.language.is_ts_family())
            .filter_map(|site| {
                let &(callsite_node, callsite_stable_key) = callsite_node_by_id.get(&site.id)?;
                let caller_node = *function_node_by_id.get(&site.caller)?;
                let (constraint_stable_key, precision) = by_callsite
                    .get(&callsite_node)
                    .copied()
                    .unwrap_or((site.stable_key, PointsToPrecision::FlowInsensitive));
                Some(TsPointsToCallsite {
                    caller_node,
                    callsite_node,
                    precision,
                    callsite_stable_key,
                    constraint_stable_key,
                })
            })
            .collect();

        let mut signatures = BTreeMap::<ObjectTokenId, PointsToSignature>::new();
        for node in db.semantic_nodes() {
            let function = match node.kind {
                NodeKind::FunctionParam(function, _)
                | NodeKind::FunctionRest(function)
                | NodeKind::FunctionThis(function)
                | NodeKind::FunctionReturn(function) => function,
                _ => continue,
            };
            let Some(function_node) = function_node_by_id.get(&function) else {
                continue;
            };
            let signature = signatures
                .entry(object_for_node(*function_node))
                .or_default();
            let place = SignaturePlace {
                var: var_for_node(node.id),
                stable_key: node.stable_key,
            };
            match node.kind {
                NodeKind::FunctionParam(_, position) => {
                    signature.params.insert(usize::from(position), place);
                }
                NodeKind::FunctionRest(_) => signature.rest = Some(place),
                NodeKind::FunctionThis(_) => signature.this = Some(place),
                NodeKind::FunctionReturn(_) => signature.ret = Some(place),
                _ => {}
            }
        }

        let constraints = db.semantic_constraints().to_vec();
        let mut inputs = Self {
            invocations: invocations(&constraints),
            outside_read_only: read_only_objects(&constraints),
            constraints,
            callable_objects,
            callsites,
            signatures,
        };
        // The graph is normalized in dense id order. Only copies need
        // arbitrary node keys, so avoid indexing every place a second time.
        inputs.add_copies(|id| {
            let nodes = db.semantic_nodes();
            nodes
                .get(id.0 as usize)
                .filter(|n| n.id == id)
                .or_else(|| nodes.iter().find(|n| n.id == id))
                .map(|n| n.stable_key)
        });
        inputs
    }

    /// Makes each [`ConstraintKind::FunctionCopy`] a callable object of the
    /// function it copies, with the copy's own signature. `key` gives the
    /// stable key of a node.
    pub(crate) fn add_copies(&mut self, key: impl Fn(SemanticNodeId) -> Option<StableKeyId>) {
        let mut copies = Vec::new();
        for constraint in &self.constraints {
            let ConstraintKind::FunctionCopy {
                copy,
                function,
                params,
                rest,
                this,
                ret,
            } = &constraint.kind
            else {
                continue;
            };
            let Some(&target) = self.callable_objects.get(&object_for_node(*function)) else {
                continue;
            };
            let place = |node: SemanticNodeId| {
                Some(SignaturePlace {
                    var: var_for_node(node),
                    stable_key: key(node)?,
                })
            };
            let signature = PointsToSignature {
                params: params
                    .iter()
                    .enumerate()
                    .filter_map(|(position, param)| Some((position, place(*param)?)))
                    .collect(),
                rest: rest.and_then(place),
                this: place(*this),
                ret: place(*ret),
            };
            copies.push((object_for_node(*copy), target, signature));
        }
        for (object, target, signature) in copies {
            self.callable_objects.insert(object, target);
            self.signatures.insert(object, signature);
        }
    }
}

/// Indexes the weakest call precision and final call-constraint stable key per
/// call site from the final semantic constraints.
pub(crate) fn callsite_constraint_info(
    constraints: &[ConstraintFact],
) -> foldhash::HashMap<SemanticNodeId, (StableKeyId, PointsToPrecision)> {
    let mut by_callsite = foldhash::HashMap::default();
    for constraint in constraints {
        if let ConstraintKind::CallConstraint { callsite, .. } = constraint.kind {
            let (key, precision) = by_callsite
                .entry(callsite)
                .or_insert((constraint.stable_key, constraint.precision));
            *precision = (*precision).max(constraint.precision);
            *key = constraint.stable_key;
        }
    }
    by_callsite
}

/// The object tokens of the objects `constraints` mark as ones no code
/// outside the package can write.
fn read_only_objects(constraints: &[ConstraintFact]) -> BTreeSet<ObjectTokenId> {
    outside_read_only(constraints)
        .into_iter()
        .map(object_for_node)
        .collect()
}

/// Whether the site invokes `target` in a way the target accepts. A site or a
/// target whose invocation is not known never does.
fn invokes_compatibly(
    inputs: &TsPointsToInputs,
    callsite: SemanticNodeId,
    target: SemanticNodeId,
) -> bool {
    match (
        inputs.invocations.get(&callsite),
        inputs.invocations.get(&target),
    ) {
        (Some(&site), Some(target)) => target.admits(site),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsPointsToSolveResult {
    pub points_to: PointsToSolveResult,
    pub derived_edges: Vec<DerivedEdgeFact>,
    /// Call sites whose callee set the solve left incomplete under its budget
    /// or indirection bound.
    pub incomplete_sites: u64,
}

pub fn solve_ts_points_to(
    interner: &crate::internal_core::StableKeyInterner,
    inputs: &TsPointsToInputs,
    budget: &SolverBudget,
) -> TsPointsToSolveResult {
    solve_ts_points_to_with_output(interner, inputs, budget, None)
}

pub(crate) fn solve_ts_call_sites(
    interner: &crate::internal_core::StableKeyInterner,
    inputs: &TsPointsToInputs,
    budget: &SolverBudget,
) -> TsPointsToSolveResult {
    let selected = inputs
        .callsites
        .iter()
        .map(|site| var_for_node(site.callsite_node))
        .collect();
    solve_ts_points_to_with_output(interner, inputs, budget, Some(&selected))
}

fn solve_ts_points_to_with_output(
    interner: &crate::internal_core::StableKeyInterner,
    inputs: &TsPointsToInputs,
    budget: &SolverBudget,
    selected: Option<&HashSet<PtVarId>>,
) -> TsPointsToSolveResult {
    let constraints = project_constraints(interner, inputs);
    let calls = project_calls(inputs);
    let points_to = solve_points_to_logged(
        "call_graph",
        interner,
        &constraints,
        &calls,
        budget.points_to_budget(),
        selected,
    );
    let sets = points_to
        .sets
        .iter()
        .map(|set| (set.variable, set))
        .collect::<BTreeMap<_, _>>();
    // Membership-only dedup by StableKeyId; emission order is assigned below via
    // `SolverOutput::normalized` (resolved-text sort), never allocation order.
    let mut edges = std::collections::HashMap::new();
    let mut incomplete_sites = 0_u64;

    for callsite in &inputs.callsites {
        let Some(set) = sets.get(&var_for_node(callsite.callsite_node)) else {
            continue;
        };
        // An incomplete set still derives its edges, with the set's status: every
        // object in it was derived, and the site is reported as incomplete.
        match set.status {
            PointsToStatus::Present => {}
            PointsToStatus::BudgetExceeded | PointsToStatus::IndirectionBound => {
                incomplete_sites += 1
            }
            PointsToStatus::Unknown
            | PointsToStatus::Unsupported
            | PointsToStatus::SetupMissing => {
                continue;
            }
        }
        let claim = site_claim(inputs, &points_to, callsite, set);
        for object in &set.objects {
            let Some((target, target_stable_key)) = inputs.callable_objects.get(object) else {
                continue;
            };
            let Some((_, caller_stable_key)) = inputs
                .callable_objects
                .get(&object_for_node(callsite.caller_node))
            else {
                continue;
            };
            // The calls whose bindings carried values to the callee name the
            // call and the signature place they bound.
            let bindings = points_to
                .call_bindings
                .get(&var_for_node(callsite.callsite_node))
                .into_iter()
                .flatten()
                .flat_map(|binding| {
                    [
                        ContributingFact {
                            stable_key: binding.call,
                        },
                        ContributingFact {
                            stable_key: binding.place,
                        },
                    ]
                });
            let provenance = DerivedEdgeProvenance::new(
                interner,
                [
                    ContributingFact {
                        stable_key: callsite.constraint_stable_key,
                    },
                    ContributingFact {
                        stable_key: callsite.callsite_stable_key,
                    },
                    ContributingFact {
                        stable_key: *target_stable_key,
                    },
                    ContributingFact {
                        stable_key: set.stable_key,
                    },
                ]
                .into_iter()
                .chain(bindings),
                &ConstraintKind::call_at(callsite.callsite_node),
                0,
            );
            let stable_key = stable_key_from_parts(
                interner,
                FactFamily::SolverDerivedEdge,
                &[
                    ("source", interner.resolve(*caller_stable_key).to_string()),
                    ("target", interner.resolve(*target_stable_key).to_string()),
                    ("provenance", provenance.stable_key_fragment(interner)),
                ],
            );
            // Heuristic inputs weaken the whole set, but not what is known of
            // the functions it held before them. The site stays open for the
            // values they brought.
            let strong = points_to
                .strong_members
                .get(&set.variable)
                .filter(|(members, _)| {
                    claim == EdgeClaim::Unassigned
                        && set.status == PointsToStatus::Present
                        && callsite.precision <= PointsToPrecision::LocalFlowSensitive
                        && members.contains(object)
                });
            let (precision, claim) = match strong {
                Some((_, precision)) => (*precision, EdgeClaim::Open(Inflow::UnknownPosition)),
                None => (set.precision, claim.clone()),
            };
            let edge = DerivedEdgeFact {
                id: DerivedEdgeId(0),
                source: callsite.caller_node,
                target: *target,
                status: set.status,
                precision: precision.max(callsite.precision),
                stable_key,
                provenance,
                claim,
            };
            // Copies of one function are that function: keep its best evidence.
            match edges.entry(stable_key) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(edge);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if edge.precision < entry.get().precision {
                        entry.insert(edge);
                    }
                }
            }
        }
    }

    // Direct/policy consumers must never observe allocation-order emission.
    let derived_edges = crate::analysis_neutral::solver::store::SolverOutput {
        derived_edges: edges.into_values().collect(),
        ..crate::analysis_neutral::solver::store::SolverOutput::default()
    }
    .normalized(interner)
    .derived_edges;

    TsPointsToSolveResult {
        points_to,
        derived_edges,
        incomplete_sites,
    }
}

/// What the edges derived at a call site claim.
///
/// A site is exact when the solve finished within its budget, the site's
/// callee set is complete, no value from outside the package can reach it,
/// its inputs were at most local flow-sensitive and it holds one function.
/// The claim rests on the solve seeing every write of every binding, on no
/// inward flow and on the budget, and, when the function was read from a
/// heap slot, on no other package writing that field or a prototype the read
/// went through. That the import links and the exported paths the site
/// reads stay as they are is assumed too; the solve does not record it.
///
/// A site that calls a function only `new` may invoke, or constructs with
/// one that cannot be constructed, throws before the function runs: it claims
/// nothing, and so does a site or a function whose invocation is not known.
///
/// The same site holding several functions is complete: it reaches some of
/// them and nothing else. A site values from outside can reach is open, with
/// the most specific way they reach it. An open site still claims its one
/// function exactly when the only way in is a field of an object outside code
/// holds: the claim then rests on outside code not writing that field, and
/// the site stays open. Any other site claims nothing beyond its precision.
fn site_claim(
    inputs: &TsPointsToInputs,
    points_to: &PointsToSolveResult,
    callsite: &TsPointsToCallsite,
    set: &PointsToSetFact,
) -> EdgeClaim {
    if points_to.budget_status != PointsToBudgetStatus::WithinBudget
        || set.status != PointsToStatus::Present
        || callsite.precision > PointsToPrecision::LocalFlowSensitive
    {
        return EdgeClaim::Unassigned;
    }
    let grounds = points_to
        .grounds
        .get(&set.variable)
        .copied()
        .unwrap_or_default();
    // An object that is no function makes the call throw: it reaches no
    // function, so the claim is about the functions the set holds.
    // The copies of one function are that function.
    let functions = set
        .objects
        .iter()
        .filter_map(|object| inputs.callable_objects.get(object))
        .map(|(target, _)| *target)
        .collect::<std::collections::BTreeSet<_>>();
    if let Some(inflow) = grounds.inflow {
        // The package stores one function in the field the callee is read
        // from, and the one way another value reaches the site is code
        // outside writing that field, or an export or a prototype the read
        // goes through. Under the assumption that it does not, the site
        // reaches the function. A store of the package through an open base
        // may be such a write by the package itself, so it rules the claim
        // out, as any other kind of inflow does.
        let only_outside_writes = grounds.inflows == InflowSet::of(Inflow::EscapedObject);
        let one_function = functions.len() == 1
            && functions
                .iter()
                .all(|target| invokes_compatibly(inputs, callsite.callsite_node, *target));
        if only_outside_writes && one_function {
            let mut assumptions = vec![
                Assumption::SealedBindings,
                Assumption::WithinBudget,
                Assumption::ExportNotRewritten,
                Assumption::PrototypeClosed,
                Assumption::NoOutsideFieldWrite,
            ];
            assumptions.sort();
            return EdgeClaim::ExactOpen(assumptions, inflow);
        }
        return EdgeClaim::Open(inflow);
    }
    if set.precision > PointsToPrecision::LocalFlowSensitive {
        return EdgeClaim::Unassigned;
    }
    match functions.len() {
        0 => EdgeClaim::Unassigned,
        1 if !functions
            .iter()
            .all(|target| invokes_compatibly(inputs, callsite.callsite_node, *target)) =>
        {
            EdgeClaim::Unassigned
        }
        1 => {
            let mut assumptions = vec![
                Assumption::SealedBindings,
                Assumption::NoInwardFlow,
                Assumption::WithinBudget,
            ];
            if grounds.through_slot {
                assumptions.extend([Assumption::PrototypeClosed, Assumption::NoOutsideFieldWrite]);
            }
            assumptions.sort();
            EdgeClaim::Exact(assumptions)
        }
        _ => EdgeClaim::Complete,
    }
}

/// What a solve answers at one call site: the claim its edges carry and the
/// functions its callee set holds. A site the solve left no set for answers
/// `Unknown` with no claim and no targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SiteAnswer {
    pub(crate) callsite: SemanticNodeId,
    pub(crate) status: PointsToStatus,
    pub(crate) claim: EdgeClaim,
    pub(crate) targets: std::collections::BTreeSet<SemanticNodeId>,
}

/// The answer of every call site of `inputs`, in the order of its call sites.
pub(crate) fn site_answers(
    inputs: &TsPointsToInputs,
    result: &TsPointsToSolveResult,
) -> Vec<SiteAnswer> {
    let sets = result
        .points_to
        .sets
        .iter()
        .map(|set| (set.variable, set))
        .collect::<BTreeMap<_, _>>();
    inputs
        .callsites
        .iter()
        .map(|callsite| {
            let Some(set) = sets.get(&var_for_node(callsite.callsite_node)) else {
                return SiteAnswer {
                    callsite: callsite.callsite_node,
                    status: PointsToStatus::Unknown,
                    claim: EdgeClaim::Unassigned,
                    targets: Default::default(),
                };
            };
            SiteAnswer {
                callsite: callsite.callsite_node,
                status: set.status,
                claim: site_claim(inputs, &result.points_to, callsite, set),
                targets: set
                    .objects
                    .iter()
                    .filter_map(|object| inputs.callable_objects.get(object))
                    .map(|(target, _)| *target)
                    .collect(),
            }
        })
        .collect()
}

/// Writes the solver input `solve_ts_points_to` would solve, for the
/// stored-input solver benchmark.
#[cfg(test)]
pub(crate) fn write_solver_input(
    path: &std::path::Path,
    interner: &crate::internal_core::StableKeyInterner,
    inputs: &TsPointsToInputs,
) -> anyhow::Result<()> {
    crate::analysis_neutral::points_to::stored::write(
        path,
        interner,
        &project_constraints(interner, inputs),
        &project_calls(inputs),
    )
}

fn project_constraints(
    interner: &crate::internal_core::StableKeyInterner,
    inputs: &TsPointsToInputs,
) -> Vec<PointsToConstraintFact> {
    let mut projected = Vec::with_capacity(inputs.constraints.len());
    for (&object, &(node, node_stable_key)) in &inputs.callable_objects {
        // A copy holds its own object; see `ConstraintKind::FunctionCopy`.
        if object != object_for_node(node) {
            continue;
        }
        projected.push((
            node_stable_key,
            "callable_object",
            PointsToPrecision::FlowInsensitive,
            PointsToConstraintKind::AddressOf {
                dst: var_for_node(node),
                object,
            },
        ));
    }
    for constraint in &inputs.constraints {
        if constraint.status != PointsToStatus::Present {
            continue;
        }
        match &constraint.kind {
            ConstraintKind::CopyEdge { dst, src } => {
                projected.push((
                    constraint.stable_key,
                    "copy",
                    constraint.precision,
                    PointsToConstraintKind::Copy {
                        dst: var_for_node(*dst),
                        src: var_for_node(*src),
                    },
                ));
            }
            ConstraintKind::Alloc { dst, object } => {
                let object_token = object_for_node(*object);
                projected.push((
                    constraint.stable_key,
                    "allocation_object",
                    constraint.precision,
                    PointsToConstraintKind::AddressOf {
                        dst: var_for_node(*object),
                        object: object_token,
                    },
                ));
                projected.push((
                    constraint.stable_key,
                    "allocation_destination",
                    constraint.precision,
                    PointsToConstraintKind::AddressOf {
                        dst: var_for_node(*dst),
                        object: object_token,
                    },
                ));
            }
            ConstraintKind::FieldLoad { dst, base, field } => {
                projected.push((
                    constraint.stable_key,
                    "field_load",
                    constraint.precision,
                    PointsToConstraintKind::FieldLoad {
                        dst: var_for_node(*dst),
                        base: var_for_node(*base),
                        field: field.clone(),
                    },
                ));
            }
            ConstraintKind::FieldStore { base, field, src } => {
                projected.push((
                    constraint.stable_key,
                    "field_store",
                    constraint.precision,
                    PointsToConstraintKind::FieldStore {
                        base: var_for_node(*base),
                        field: field.clone(),
                        src: var_for_node(*src),
                    },
                ));
            }
            ConstraintKind::CallConstraint {
                callsite,
                callee: Some(callee),
                ..
            } if callsite != callee => {
                // The callsite's set is the callees: what the callee value holds.
                projected.push((
                    constraint.stable_key,
                    "call_callee",
                    constraint.precision,
                    PointsToConstraintKind::Copy {
                        dst: var_for_node(*callsite),
                        src: var_for_node(*callee),
                    },
                ));
            }
            ConstraintKind::FunctionCopy { copy, .. } => {
                projected.push((
                    constraint.stable_key,
                    "function_copy",
                    PointsToPrecision::FlowInsensitive,
                    PointsToConstraintKind::AddressOf {
                        dst: var_for_node(*copy),
                        object: object_for_node(*copy),
                    },
                ));
            }
            ConstraintKind::CallConstraint { .. }
            | ConstraintKind::ModelEdge { .. }
            | ConstraintKind::TypeConstraint { .. }
            | ConstraintKind::Invocation { .. }
            | ConstraintKind::OutsideReadOnly { .. }
            | ConstraintKind::CopyCall { .. } => {}
        }
    }

    // Key texts are written in parallel chunks (holding one StableKeyReadView
    // per chunk to avoid RwLock contention across worker threads) and interned
    // in sorted key order.
    let texts: Vec<String> = if projected.len() < 65_536 {
        let view = interner.read_view();
        projected
            .iter()
            .map(|(source, relation, _, _)| {
                stable_key_text_from_parts(
                    FactFamily::PointsToConstraint,
                    &[("source", view.text(*source)), ("relation", *relation)],
                )
            })
            .collect()
    } else {
        projected
            .par_chunks(512)
            .map(|chunk| {
                let view = interner.read_view();
                chunk
                    .iter()
                    .map(|(source, relation, _, _)| {
                        stable_key_text_from_parts(
                            FactFamily::PointsToConstraint,
                            &[("source", view.text(*source)), ("relation", *relation)],
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .flatten()
            .collect()
    };
    // Sort references instead of moving constraint payloads or hashing
    // every key again. Keep the first kind and weakest precision on ties.
    let mut order: Vec<_> = texts.iter().map(String::as_str).enumerate().collect();
    order.sort_unstable_by_key(|&(index, text)| (text, index));
    order.dedup_by(|(index, text), (first, previous)| {
        if text != previous {
            return false;
        }
        projected[*first].2 = projected[*first].2.max(projected[*index].2);
        true
    });
    let keys: Vec<_> = order.iter().map(|&(_, text)| text).collect();
    let interned = interner.intern_batch(&keys);
    order
        .into_iter()
        .zip(interned)
        .enumerate()
        .map(|(index, ((source, _), stable_key))| {
            let (_, _, precision, kind) = &projected[source];
            PointsToConstraintFact {
                id: PointsToConstraintId(index as u64),
                stable_key,
                kind: kind.clone(),
                status: PointsToStatus::Present,
                precision: *precision,
            }
        })
        .collect()
}

/// The calls that pass values in or read a result, for the solver's call rule.
/// A call that only names its callee adds nothing the constraints do not.
fn project_calls(inputs: &TsPointsToInputs) -> PointsToCallInputs {
    let mut copies = BTreeMap::<SemanticNodeId, Vec<(ObjectTokenId, ObjectTokenId)>>::new();
    for constraint in &inputs.constraints {
        if let ConstraintKind::CopyCall {
            callsite,
            function,
            copy,
        } = constraint.kind
        {
            copies
                .entry(callsite)
                .or_default()
                .push((object_for_node(function), object_for_node(copy)));
        }
    }
    let calls = inputs
        .constraints
        .iter()
        .filter(|constraint| constraint.status == PointsToStatus::Present)
        .filter_map(|constraint| match &constraint.kind {
            ConstraintKind::CallConstraint {
                callsite,
                receiver,
                arguments,
                spread_from,
                result,
                ..
            } => {
                // A call that binds nothing is kept too: the solve records
                // what each callee set held before its heuristic inputs.
                // The callsite's set is the site's callees: the callee place
                // copies into it, and so does the object model.
                Some(PointsToCall {
                    stable_key: constraint.stable_key,
                    callee: var_for_node(*callsite),
                    receiver: receiver.map(var_for_node),
                    arguments: arguments.iter().copied().map(var_for_node).collect(),
                    spread_from: *spread_from,
                    result: result.map(var_for_node),
                    precision: constraint.precision,
                    copies: copies.get(callsite).cloned().unwrap_or_default(),
                })
            }
            _ => None,
        })
        .collect();
    PointsToCallInputs {
        calls,
        signatures: inputs.signatures.clone(),
        outside_read_only: inputs.outside_read_only.clone(),
    }
}

fn var_for_node(node: SemanticNodeId) -> PtVarId {
    crate::analysis_neutral::points_to::vars::semantic_node_var(node)
}

fn object_for_node(node: SemanticNodeId) -> ObjectTokenId {
    ObjectTokenId(node.0)
}

pub fn budget_status(result: &PointsToSolveResult) -> BudgetStatus {
    BudgetStatus::from_points_to(result.budget_status)
}

pub(crate) mod package_graph;
#[cfg(test)]
mod solver_composition;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_slots_cannot_alias_unrelated_semantic_nodes() {
        let interner = crate::internal_core::test_stable_key_interner();
        let caller = SemanticNodeId(1);
        let target = SemanticNodeId(2);
        let loaded = SemanticNodeId(3);
        let object = SemanticNodeId(4);
        // The first dynamic heap slot has raw ID 5. A semantic node numbered
        // 5 is an unrelated variable and must never inherit that slot's value.
        let unrelated = SemanticNodeId(5);
        let invoked = SemanticNodeId(6);
        let constraints = [
            (
                "allocate",
                ConstraintKind::Alloc {
                    dst: object,
                    object,
                },
            ),
            (
                "store",
                ConstraintKind::FieldStore {
                    base: object,
                    field: "method".into(),
                    src: target,
                },
            ),
            (
                "load",
                ConstraintKind::FieldLoad {
                    dst: loaded,
                    base: object,
                    field: "method".into(),
                },
            ),
            (
                "callee",
                ConstraintKind::CopyEdge {
                    dst: invoked,
                    src: loaded,
                },
            ),
            ("call:unrelated", ConstraintKind::call_at(unrelated)),
            ("call:invoked", ConstraintKind::call_at(invoked)),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (key, kind))| ConstraintFact {
            id: crate::analysis_neutral::ids::SemanticConstraintId(index as u64),
            kind,
            status: PointsToStatus::Present,
            precision: PointsToPrecision::FlowInsensitive,
            stable_key: interner.intern(key),
        })
        .collect();
        let inputs = TsPointsToInputs {
            constraints,
            callable_objects: BTreeMap::from([
                (
                    object_for_node(caller),
                    (caller, interner.intern("function:caller")),
                ),
                (
                    object_for_node(target),
                    (target, interner.intern("function:target")),
                ),
            ]),
            callsites: [unrelated, invoked]
                .into_iter()
                .map(|node| TsPointsToCallsite {
                    precision: PointsToPrecision::FlowInsensitive,
                    caller_node: caller,
                    callsite_node: node,
                    callsite_stable_key: interner.intern(format!("site:{}", node.0)),
                    constraint_stable_key: interner.intern(format!("constraint:{}", node.0)),
                })
                .collect(),
            signatures: BTreeMap::new(),
            invocations: BTreeMap::new(),
            outside_read_only: BTreeSet::new(),
        };
        let result = solve_ts_points_to(&interner, &inputs, &SolverBudget::default());
        assert_eq!(budget_status(&result.points_to), BudgetStatus::WithinBudget);
        assert!(
            result
                .points_to
                .sets
                .iter()
                .all(|set| { set.variable != var_for_node(unrelated) || set.objects.is_empty() })
        );
        assert!(result.points_to.sets.iter().any(|set| {
            set.variable == var_for_node(invoked) && set.objects == [object_for_node(target)]
        }));
        assert_eq!(result.derived_edges.len(), 1);
        assert_eq!(result.derived_edges[0].target, target);
    }
}
