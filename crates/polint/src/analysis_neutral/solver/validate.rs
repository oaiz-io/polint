//! Solver validation pass + D-12 cycle detection (D-06, D-11, D-12).
//!
//! Mirrors `analysis::semantic_graph::validate`: emits an evidence-bearing
//! [`Diagnostic`] per problem rather than silently dropping a malformed row —
//!
//! - duplicate stable keys across derived edges,
//! - dangling derived-edge endpoints (a `source`/`target` not present in the
//!   `SemanticNodeId` set the solver derived over),
//! - dense IDs that are not contiguous (`0..n`) and stable-key-sorted, and
//! - the precision ceiling (D-06): a derived edge must never claim
//!   `FactPrecision::Exact` — derived edges are an over-approximation.
//!
//! ## D-12 cycle detection (closed-input-set / single-fixpoint contract)
//!
//! [`detect_solver_summary_cycle`] proves no solver↔summary loop is admitted.
//! Function/procedure summaries are an *input* snapshot to the solver, never re-fed
//! into the same fixpoint as they are produced. A constraint set that would create a
//! `solver → summary → solver` cycle — modeled as a directed cycle in the
//! value-flow (`CopyEdge`) graph that passes through a `CallConstraint` (summary)
//! node — is DETECTED and reported as a bounded diagnostic rather than allowed to
//! diverge. This is the concrete mechanism behind D-11's "closed input set / single
//! fixpoint per run / bounded outer iterations": the solver's value flow is
//! deterministic and terminating because the cycle is detected and the back-edge is
//! not re-expanded.

use std::collections::BTreeSet;

use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};

use crate::analysis_api::FactPrecision;
use crate::analysis_neutral::ids::SemanticNodeId;
use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
use crate::analysis_neutral::semantic_graph::facts::SemanticNodeFact;
use crate::analysis_neutral::solver::facts::{DerivedEdgeFact, derived_edge_precision_ceiling};
use crate::analysis_neutral::solver::store::SOLVER_PROVIDER_ID;
use crate::internal_core::{
    Diagnostic, DiagnosticRange as TextRange, StableKeyId, StableKeyReadView,
};

/// Validates the solver's derived-edge rows, emitting an evidence-bearing
/// [`Diagnostic`] per problem (D-06). Operates over the normalized rows the store
/// holds; `node_ids` is the set of `SemanticNodeId`s the solver derived over (the
/// edge endpoints must reference nodes that exist in the input graph).
pub fn validate_derived_edges(
    interner: &crate::internal_core::StableKeyInterner,
    derived_edges: &[DerivedEdgeFact],
    node_ids: &BTreeSet<SemanticNodeId>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    validate_derived_edges_impl(
        interner,
        derived_edges,
        !node_ids.is_empty(),
        |id| node_ids.contains(&id),
        diagnostics,
    );
}

/// Validates derived edges against the stored semantic nodes using an O(1)
/// dense-id check when the node table is already normalized (`0..n`).
pub(crate) fn validate_derived_edges_with_nodes(
    interner: &crate::internal_core::StableKeyInterner,
    derived_edges: &[DerivedEdgeFact],
    nodes: &[SemanticNodeFact],
    diagnostics: &mut Vec<Diagnostic>,
) {
    let dense = nodes
        .iter()
        .enumerate()
        .all(|(index, node)| node.id.0 == index as u64);
    let sparse_set = if dense {
        None
    } else {
        let mut set = HashSet::with_capacity(nodes.len());
        for node in nodes {
            set.insert(node.id);
        }
        Some(set)
    };
    validate_derived_edges_impl(
        interner,
        derived_edges,
        !nodes.is_empty(),
        |id| match &sparse_set {
            None => (id.0 as usize) < nodes.len(),
            Some(set) => set.contains(&id),
        },
        diagnostics,
    );
}

fn validate_derived_edges_impl(
    interner: &crate::internal_core::StableKeyInterner,
    derived_edges: &[DerivedEdgeFact],
    check_nodes: bool,
    has_node: impl Fn(SemanticNodeId) -> bool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let keys = interner.read_view();

    // Duplicate stable keys (interner maps text bijectively to StableKeyId).
    check_duplicate_stable_keys(
        diagnostics,
        &keys,
        derived_edges.len(),
        derived_edges.iter().map(|row| row.stable_key),
    );

    // Dense IDs contiguous (0..n) and stable-key-sorted by resolved text.
    check_dense_ids_sorted(
        diagnostics,
        derived_edges
            .iter()
            .map(|row| (row.id.0, keys.text(row.stable_key))),
    );

    for edge in derived_edges {
        // Dangling endpoint references.
        if check_nodes {
            if !has_node(edge.source) {
                push_diagnostic(
                    diagnostics,
                    keys.text(edge.stable_key),
                    "source",
                    "dangling derived edge source node reference",
                );
            }
            if !has_node(edge.target) {
                push_diagnostic(
                    diagnostics,
                    keys.text(edge.stable_key),
                    "target",
                    "dangling derived edge target node reference",
                );
            }
        }

        // Precision ceiling (D-06): a derived edge must never claim Exact.
        if derived_edge_precision_ceiling(edge.precision) == FactPrecision::Exact {
            diagnostics.push(precision_ceiling_diagnostic(keys.text(edge.stable_key)));
        }
    }
}

/// Precision-ceiling check for derived edges (D-06).
///
/// A derived edge is an over-approximation and must never claim the exact tier.
/// Returns a diagnostic when the (already-mapped) kernel precision is
/// [`FactPrecision::Exact`].
pub fn reject_exact_precision(precision: FactPrecision, stable_key: &str) -> Option<Diagnostic> {
    if precision == FactPrecision::Exact {
        Some(precision_ceiling_diagnostic(stable_key))
    } else {
        None
    }
}

/// D-12 cycle detection: prove no `solver → summary → solver` loop is admitted.
///
/// Builds the directed value-flow graph from the input `CopyEdge` constraints, marks
/// the nodes that are `CallConstraint` (summary) anchors, and detects a directed
/// cycle that passes through a summary node. Such a cycle is the structural shape of
/// a `solver → summary → solver` loop: a derived edge feeding back into a summary
/// that re-enters the solver. Because summaries are an INPUT snapshot (never re-fed
/// into the same fixpoint), the cycle is DETECTED and reported as a bounded
/// diagnostic — the solver does not diverge. Returns the number of distinct summary
/// nodes implicated in a cycle (0 when the constraint set is acyclic through
/// summaries), and pushes one diagnostic per implicated summary node.
///
/// This is deterministic: the traversal is over `BTreeMap`/`BTreeSet`-ordered
/// adjacency, so the diagnostics are emitted in stable node order.
pub fn detect_solver_summary_cycle(
    constraints: &[ConstraintFact],
    diagnostics: &mut Vec<Diagnostic>,
) -> usize {
    // Summary (CallConstraint) anchor nodes. Skip building the value-flow graph
    // when no summary constraints exist.
    let mut summary_nodes: Vec<SemanticNodeId> = Vec::new();
    for constraint in constraints {
        if let ConstraintKind::CallConstraint { callsite, .. } = &constraint.kind {
            summary_nodes.push(*callsite);
        }
    }
    if summary_nodes.is_empty() {
        return 0;
    }
    summary_nodes.sort_unstable();
    summary_nodes.dedup();

    // Map SemanticNodeId -> dense u32 index for fast array-backed Tarjan SCC.
    let mut node_to_idx: HashMap<SemanticNodeId, u32> = HashMap::new();
    let mut adjacency: Vec<Vec<u32>> = Vec::new();
    let intern_node = |node: SemanticNodeId,
                       node_to_idx: &mut HashMap<SemanticNodeId, u32>,
                       adjacency: &mut Vec<Vec<u32>>|
     -> u32 {
        if let Some(&idx) = node_to_idx.get(&node) {
            return idx;
        }
        let idx = adjacency.len() as u32;
        node_to_idx.insert(node, idx);
        adjacency.push(Vec::new());
        idx
    };

    for constraint in constraints {
        if let ConstraintKind::CopyEdge { dst, src } = &constraint.kind {
            let src_idx = intern_node(*src, &mut node_to_idx, &mut adjacency);
            let dst_idx = intern_node(*dst, &mut node_to_idx, &mut adjacency);
            adjacency[src_idx as usize].push(dst_idx);
        }
    }

    // A summary node participates in a solver↔summary cycle iff it lies on a
    // directed cycle in the value-flow graph. The set of nodes lying on a cycle
    // is a graph invariant independent of DFS traversal order; sorting
    // `summary_nodes` keeps diagnostic emission deterministic.
    let on_cycle = nodes_on_cycle(&adjacency);
    let mut implicated_count = 0usize;

    for node in summary_nodes {
        if node_to_idx
            .get(&node)
            .is_some_and(|&idx| on_cycle[idx as usize])
        {
            push_diagnostic(
                diagnostics,
                &format!("summary|node|{}", node.0),
                "cycle",
                "solver-summary cycle detected and bounded: summaries are an input \
                 snapshot, never re-fed into the same fixpoint (D-12)",
            );
            implicated_count += 1;
        }
    }

    implicated_count
}

/// Dense boolean mask of all nodes lying on a directed cycle of `adjacency`,
/// computed in one iterative Tarjan SCC pass (no recursion, so deep graphs
/// cannot blow the stack).
///
/// A node is on a cycle iff its strongly-connected component has more than one
/// member OR it has a self-loop edge.
fn nodes_on_cycle(adjacency: &[Vec<u32>]) -> Vec<bool> {
    const UNVISITED: u32 = u32::MAX;
    let n = adjacency.len();
    let mut index_of = vec![UNVISITED; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut on_cycle = vec![false; n];
    let mut scc_stack: Vec<u32> = Vec::new();
    let mut work: Vec<(u32, usize)> = Vec::new();
    let mut next_index: u32 = 0;

    for root in 0..n {
        if index_of[root] != UNVISITED || adjacency[root].is_empty() {
            continue;
        }
        let root_u32 = root as u32;
        index_of[root] = next_index;
        lowlink[root] = next_index;
        next_index += 1;
        scc_stack.push(root_u32);
        on_stack[root] = true;
        work.push((root_u32, 0));

        while let Some((node, next)) = work.last_mut() {
            let u = *node as usize;
            let successors = &adjacency[u];
            if *next < successors.len() {
                let w = successors[*next];
                *next += 1;
                let wu = w as usize;
                if wu == u {
                    on_cycle[u] = true;
                }
                let iw = index_of[wu];
                if iw == UNVISITED {
                    index_of[wu] = next_index;
                    lowlink[wu] = next_index;
                    next_index += 1;
                    scc_stack.push(w);
                    on_stack[wu] = true;
                    work.push((w, 0));
                } else if on_stack[wu] && iw < lowlink[u] {
                    lowlink[u] = iw;
                }
            } else {
                if lowlink[u] == index_of[u] {
                    let pos = scc_stack
                        .iter()
                        .rposition(|&w| w == *node)
                        .expect("scc root on stack");
                    let multi = scc_stack.len() - pos > 1;
                    for &w in &scc_stack[pos..] {
                        let wu = w as usize;
                        on_stack[wu] = false;
                        if multi {
                            on_cycle[wu] = true;
                        }
                    }
                    scc_stack.truncate(pos);
                }
                work.pop();
                if let Some((parent, _)) = work.last() {
                    let pu = *parent as usize;
                    if lowlink[u] < lowlink[pu] {
                        lowlink[pu] = lowlink[u];
                    }
                }
            }
        }
    }

    on_cycle
}

fn check_duplicate_stable_keys(
    diagnostics: &mut Vec<Diagnostic>,
    keys: &StableKeyReadView<'_>,
    expected_len: usize,
    ids: impl Iterator<Item = StableKeyId>,
) {
    let mut seen = HashSet::with_capacity(expected_len);
    for id in ids {
        if !seen.insert(id) {
            push_diagnostic(
                diagnostics,
                keys.text(id),
                "stable_key",
                "duplicate stable key",
            );
        }
    }
}

/// Asserts the dense IDs are exactly `0..n` in stable-key order.
fn check_dense_ids_sorted<'a>(
    diagnostics: &mut Vec<Diagnostic>,
    rows: impl Iterator<Item = (u64, &'a str)>,
) {
    let mut previous_key: Option<&str> = None;
    for (index, (id, stable_key)) in rows.enumerate() {
        if id != index as u64 {
            push_diagnostic(
                diagnostics,
                stable_key,
                "id",
                "dense id is not contiguous with the stable-key sort order",
            );
        }
        if let Some(previous) = previous_key
            && previous > stable_key
        {
            push_diagnostic(
                diagnostics,
                stable_key,
                "stable_key",
                "rows are not sorted by stable key",
            );
        }
        previous_key = Some(stable_key);
    }
}

fn push_diagnostic(
    diagnostics: &mut Vec<Diagnostic>,
    stable_key: &str,
    field: &'static str,
    reason: &'static str,
) {
    diagnostics.push(
        Diagnostic::error(
            "polint/internal",
            "<workspace>",
            TextRange::point(1, 1),
            "Solver validation failed for a derived-edge stable key.".to_string(),
        )
        .with_evidence("family", "SolverDerivedEdge")
        .with_evidence("stable_key", stable_key.to_string())
        .with_evidence("field", field)
        .with_evidence("reason", reason),
    );
}

fn precision_ceiling_diagnostic(stable_key: &str) -> Diagnostic {
    Diagnostic::error(
        "polint/internal",
        "<workspace>",
        TextRange::point(1, 1),
        format!("Solver precision ceiling exceeded for {SOLVER_PROVIDER_ID}."),
    )
    .with_evidence("family", "SolverDerivedEdge")
    .with_evidence("stable_key", stable_key.to_string())
    .with_evidence("field", "precision")
    .with_evidence(
        "reason",
        "precision ceiling exceeded: derived edges must not claim Exact",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_api::FactFamily;
    use crate::analysis_neutral::ids::{DerivedEdgeId, SemanticConstraintId, SemanticNodeId};
    use crate::analysis_neutral::points_to::facts::{PointsToPrecision, PointsToStatus};
    use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
    use crate::analysis_neutral::solver::provenance::{ContributingFact, DerivedEdgeProvenance};

    fn provenance() -> DerivedEdgeProvenance {
        let interner = crate::internal_core::test_stable_key_interner();
        DerivedEdgeProvenance::new(
            &interner,
            vec![ContributingFact::from_parts(
                &interner,
                FactFamily::PointsToConstraint,
                &[("constraint", "copy".to_string())],
            )],
            &ConstraintKind::CopyEdge {
                dst: SemanticNodeId(1),
                src: SemanticNodeId(2),
            },
            1,
        )
    }

    fn edge(id: u64, source: u64, target: u64, stable_key: &str) -> DerivedEdgeFact {
        DerivedEdgeFact {
            id: DerivedEdgeId(id),
            source: SemanticNodeId(source),
            target: SemanticNodeId(target),
            status: PointsToStatus::Present,
            precision: PointsToPrecision::FlowInsensitive,
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
            provenance: provenance(),
            claim: crate::analysis_neutral::points_to::tiers::EdgeClaim::Unassigned,
        }
    }

    fn copy(src: u64, dst: u64, stable_key: &str) -> ConstraintFact {
        ConstraintFact {
            id: SemanticConstraintId(0),
            kind: ConstraintKind::CopyEdge {
                dst: SemanticNodeId(dst),
                src: SemanticNodeId(src),
            },
            status: PointsToStatus::Present,
            precision: PointsToPrecision::FlowInsensitive,
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    fn call_constraint(callsite: u64, stable_key: &str) -> ConstraintFact {
        ConstraintFact {
            id: SemanticConstraintId(0),
            kind: ConstraintKind::call_at(SemanticNodeId(callsite)),
            status: PointsToStatus::Present,
            precision: PointsToPrecision::FlowInsensitive,
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    #[test]
    fn valid_edges_produce_no_diagnostics() {
        let node_ids: BTreeSet<SemanticNodeId> =
            [SemanticNodeId(0), SemanticNodeId(1)].into_iter().collect();
        let edges = vec![edge(0, 0, 1, "edge|copy_edge|a")];
        let mut diagnostics = Vec::new();
        validate_derived_edges(
            &crate::internal_core::test_stable_key_interner(),
            &edges,
            &node_ids,
            &mut diagnostics,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn precision_ceiling_helper_rejects_fact_precision_exact() {
        assert!(reject_exact_precision(FactPrecision::Exact, "k").is_some());
        assert!(reject_exact_precision(FactPrecision::SetupAware, "k").is_none());
        assert!(reject_exact_precision(FactPrecision::Heuristic, "k").is_none());
    }

    #[test]
    fn duplicate_stable_keys_are_rejected() {
        let node_ids: BTreeSet<SemanticNodeId> =
            [SemanticNodeId(0), SemanticNodeId(1)].into_iter().collect();
        let edges = vec![
            edge(0, 0, 1, "edge|copy_edge|dup"),
            edge(1, 0, 1, "edge|copy_edge|dup"),
        ];
        let mut diagnostics = Vec::new();
        validate_derived_edges(
            &crate::internal_core::test_stable_key_interner(),
            &edges,
            &node_ids,
            &mut diagnostics,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| format!("{d:?}").contains("duplicate stable key")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn dangling_endpoint_is_rejected() {
        let node_ids: BTreeSet<SemanticNodeId> = [SemanticNodeId(0)].into_iter().collect();
        // target node 9 is not in the node set.
        let edges = vec![edge(0, 0, 9, "edge|copy_edge|a")];
        let mut diagnostics = Vec::new();
        validate_derived_edges(
            &crate::internal_core::test_stable_key_interner(),
            &edges,
            &node_ids,
            &mut diagnostics,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| format!("{d:?}").contains("dangling derived edge target")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn non_contiguous_dense_id_is_rejected() {
        let node_ids: BTreeSet<SemanticNodeId> =
            [SemanticNodeId(0), SemanticNodeId(1)].into_iter().collect();
        // id 5 at index 0 — not contiguous.
        let edges = vec![edge(5, 0, 1, "edge|copy_edge|a")];
        let mut diagnostics = Vec::new();
        validate_derived_edges(
            &crate::internal_core::test_stable_key_interner(),
            &edges,
            &node_ids,
            &mut diagnostics,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| format!("{d:?}").contains("dense id is not contiguous")),
            "{diagnostics:?}"
        );
    }

    // -----------------------------------------------------------------------
    // D-12 cycle detection.
    // -----------------------------------------------------------------------

    #[test]
    fn acyclic_constraint_set_admits_no_solver_summary_cycle() {
        // A linear chain a -> b -> c through a summary node `b` is acyclic: the
        // summary does not reach itself, so no cycle is reported.
        let constraints = vec![
            copy(1, 2, "copy|a-b"),
            copy(2, 3, "copy|b-c"),
            call_constraint(2, "call|b"),
        ];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(implicated, 0, "{diagnostics:?}");
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn solver_summary_solver_cycle_is_detected_and_bounded() {
        // A value-flow cycle a -> b -> a passing through a summary node `b`
        // (CallConstraint at node 2) is the structural shape of a
        // solver → summary → solver loop. It MUST be detected (and bounded, not
        // divergent): the check terminates and reports the implicated summary node.
        let constraints = vec![
            copy(1, 2, "copy|a-b"),
            copy(2, 1, "copy|b-a"),
            call_constraint(2, "call|b"),
        ];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(implicated, 1, "the summary node should be implicated");
        assert!(
            diagnostics
                .iter()
                .any(|d| format!("{d:?}").contains("solver-summary cycle detected and bounded")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn cycle_detection_terminates_on_a_self_loop_summary() {
        // A degenerate self-loop b -> b on a summary node terminates (bounded by the
        // visited set) rather than diverging, and is reported.
        let constraints = vec![copy(2, 2, "copy|b-b"), call_constraint(2, "call|b")];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(implicated, 1);
    }

    #[test]
    fn non_summary_cycle_is_not_flagged_as_solver_summary_loop() {
        // A pure value-flow cycle a -> b -> a with NO summary (CallConstraint) node is
        // not a solver↔summary loop — the closed-input contract is about summaries
        // specifically — so it is not flagged here.
        let constraints = vec![copy(1, 2, "copy|a-b"), copy(2, 1, "copy|b-a")];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(implicated, 0);
        assert!(diagnostics.is_empty());
    }

    // -----------------------------------------------------------------------
    // Tarjan SCC coverage: lock the cases the prior 4 tests didn't exercise, so a
    // future regression in lowlink propagation / SCC-vs-self-loop union is caught.
    // -----------------------------------------------------------------------

    #[test]
    fn three_node_cycle_implicates_its_summary_member() {
        // A >2-node cycle 1 -> 2 -> 3 -> 1 (SCC size 3). The summary node 3 is a member,
        // so it is implicated; a non-member summary would not be.
        let constraints = vec![
            copy(1, 2, "copy|1-2"),
            copy(2, 3, "copy|2-3"),
            copy(3, 1, "copy|3-1"),
            call_constraint(3, "call|3"),
        ];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(implicated, 1, "summary node in the 3-cycle is implicated");
    }

    #[test]
    fn self_loop_inside_a_larger_scc_is_implicated() {
        // Node 2 has BOTH a self-loop and membership in the 1<->2 SCC; it must be
        // implicated exactly once (the SCC-size and self-loop signals do not double-count).
        let constraints = vec![
            copy(1, 2, "copy|1-2"),
            copy(2, 1, "copy|2-1"),
            copy(2, 2, "copy|2-2"),
            call_constraint(2, "call|2"),
        ];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(implicated, 1);
        assert_eq!(
            diagnostics.len(),
            1,
            "implicated summary reported exactly once"
        );
    }

    #[test]
    fn deep_back_edge_to_an_ancestor_is_detected() {
        // A long chain 1->2->3->4 with a back edge 4->2 forms an SCC {2,3,4} reached
        // only after a depth-3 descent — this exercises iterative-Tarjan lowlink
        // propagation up the explicit work stack. Summary node 3 (mid-SCC) is implicated;
        // node 1 (a tree-root feeding the SCC but not in it) is NOT.
        let constraints = vec![
            copy(1, 2, "copy|1-2"),
            copy(2, 3, "copy|2-3"),
            copy(3, 4, "copy|3-4"),
            copy(4, 2, "copy|4-2"),
            call_constraint(3, "call|3"),
            call_constraint(1, "call|1"),
        ];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(
            implicated, 1,
            "only the in-SCC summary node 3 is implicated, not the feeder node 1"
        );
    }

    #[test]
    fn target_only_summary_node_is_not_implicated() {
        // Summary node 9 is only a CopyEdge TARGET (no outgoing edge), so it cannot be
        // on a cycle and must never be implicated — even alongside an unrelated cycle.
        let constraints = vec![
            copy(1, 9, "copy|1-9"),
            copy(2, 3, "copy|2-3"),
            copy(3, 2, "copy|3-2"),
            call_constraint(9, "call|9"),
        ];
        let mut diagnostics = Vec::new();
        let implicated = detect_solver_summary_cycle(&constraints, &mut diagnostics);
        assert_eq!(
            implicated, 0,
            "a target-only summary node is never on a cycle"
        );
        assert!(diagnostics.is_empty());
    }
}
