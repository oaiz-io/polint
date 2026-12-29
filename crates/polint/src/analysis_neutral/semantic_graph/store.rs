use std::collections::BTreeMap;
use std::sync::OnceLock;

use foldhash::{HashMap, HashMapExt};

use crate::analysis_neutral::error::AnalysisError;
use crate::analysis_neutral::ids::{SemanticConstraintId, SemanticEdgeId, SemanticNodeId};
use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
use crate::analysis_neutral::semantic_graph::facts::{
    EdgeKind, NodeKind, SemanticEdgeFact, SemanticNodeFact,
};
use crate::internal_core::{FileId, FunctionId, StableKeyInterner};

pub const SEMANTIC_GRAPH_PROVIDER_ID: &str = "polint.semantic_graph";

/// What a call can be by the rows of a platform model only the data flow reads. It is
/// no edge of the graph, and says nothing about what else the call can reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LibraryCall {
    pub(crate) file: FileId,
    pub(crate) span: (u32, u32),
    /// A function of a library.
    pub(crate) name: String,
    /// The function of the program that one runs, and not a call of it.
    pub(crate) run: Option<FunctionId>,
}

/// Provider output for `polint.semantic_graph` — the normalized node, edge, and
/// constraint sets.
///
/// The constraint vocabulary (GRAPH-02) arrives in Plan 02 via the `constraints`
/// field: the closed `ConstraintKind`/`ConstraintFact` rows that the
/// unified solver folds over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticGraphOutput {
    /// Empty unless a rule asks for flows.
    pub(crate) library_calls: Vec<LibraryCall>,
    pub nodes: Vec<SemanticNodeFact>,
    pub edges: Vec<SemanticEdgeFact>,
    pub constraints: Vec<ConstraintFact>,
}

impl SemanticGraphOutput {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Sorts nodes and edges by `(stable_key, id)` THEN reassigns dense
    /// `SemanticNodeId`/`SemanticEdgeId` sequentially by index (D-05: dense IDs only
    /// after the stable-key sort). Edge `source`/`target` handles are remapped from
    /// the pre-sort node IDs to the post-sort dense node IDs so the adjacency stays
    /// consistent after re-densification.
    pub fn normalized(mut self, interner: &StableKeyInterner) -> Self {
        interner.sort_by_key_text(&mut self.nodes, |row| row.stable_key, |row| row.id);
        // Map each node's pre-sort id to its post-sort dense id so edges and
        // constraints can be rewritten in O(1) when ids are compact.
        enum NodeRemap {
            Dense(Vec<Option<SemanticNodeId>>),
            Sparse(HashMap<SemanticNodeId, SemanticNodeId>),
        }
        impl NodeRemap {
            fn get(&self, id: SemanticNodeId) -> Option<SemanticNodeId> {
                match self {
                    Self::Dense(table) => table.get(id.0 as usize).copied().flatten(),
                    Self::Sparse(map) => map.get(&id).copied(),
                }
            }
        }
        let max_id = self.nodes.iter().map(|node| node.id.0).max().unwrap_or(0);
        let dense_limit = (self.nodes.len() as u64).saturating_mul(2).max(64);
        let remap = if max_id < dense_limit {
            let mut table = vec![None; max_id as usize + 1];
            for (index, node) in self.nodes.iter_mut().enumerate() {
                let new_id = SemanticNodeId(index as u64);
                table[node.id.0 as usize] = Some(new_id);
                node.id = new_id;
            }
            NodeRemap::Dense(table)
        } else {
            let mut map = HashMap::with_capacity(self.nodes.len());
            for (index, node) in self.nodes.iter_mut().enumerate() {
                let new_id = SemanticNodeId(index as u64);
                map.insert(node.id, new_id);
                node.id = new_id;
            }
            NodeRemap::Sparse(map)
        };
        // Rewrite edge endpoints to the post-sort node IDs before sorting edges, so
        // an edge's `source`/`target` always reference the densified node numbering.
        for edge in &mut self.edges {
            if let Some(new_source) = remap.get(edge.source) {
                edge.source = new_source;
            }
            if let Some(new_target) = remap.get(edge.target) {
                edge.target = new_target;
            }
        }
        interner.sort_by_key_text(&mut self.edges, |row| row.stable_key, |row| row.id);
        for (index, edge) in self.edges.iter_mut().enumerate() {
            edge.id = SemanticEdgeId(index as u64);
        }
        // Rewrite every `SemanticNodeId` a constraint payload references to the
        // post-sort node numbering (the same discipline as edge endpoints), then
        // sort+densify constraints exactly as nodes/edges (D-05). Without this, a
        // constraint's node references would point at stale pre-sort node IDs after
        // re-densification.
        for constraint in &mut self.constraints {
            constraint
                .kind
                .remap_nodes(|node| remap.get(node).unwrap_or(node));
        }
        interner.sort_by_key_text(&mut self.constraints, |row| row.stable_key, |row| row.id);
        for (index, constraint) in self.constraints.iter_mut().enumerate() {
            constraint.id = SemanticConstraintId(index as u64);
        }
        self
    }

    fn validate_normalized_references(
        &self,
        interner: &StableKeyInterner,
    ) -> Result<(), AnalysisError> {
        let has_node = |id: SemanticNodeId| {
            self.nodes
                .get(id.0 as usize)
                .is_some_and(|node| node.id == id)
        };

        for edge in &self.edges {
            if !has_node(edge.source) {
                return Err(AnalysisError::InvalidFact {
                    provider: SEMANTIC_GRAPH_PROVIDER_ID,
                    reason: format!(
                        "dangling edge source {:?} for semantic edge `{}`",
                        edge.source,
                        interner.resolve(edge.stable_key)
                    ),
                });
            }
            if !has_node(edge.target) {
                return Err(AnalysisError::InvalidFact {
                    provider: SEMANTIC_GRAPH_PROVIDER_ID,
                    reason: format!(
                        "dangling edge target {:?} for semantic edge `{}`",
                        edge.target,
                        interner.resolve(edge.stable_key)
                    ),
                });
            }
        }

        // `TypeConstraint.type_fact` references the type substrate (a different
        // family) and is intentionally NOT checked here.
        for constraint in &self.constraints {
            for node in constraint.kind.referenced_nodes() {
                if !has_node(node) {
                    return Err(AnalysisError::InvalidFact {
                        provider: SEMANTIC_GRAPH_PROVIDER_ID,
                        reason: format!(
                            "dangling constraint node {:?} for semantic constraint `{}`",
                            node,
                            interner.resolve(constraint.stable_key)
                        ),
                    });
                }
            }
        }

        Ok(())
    }
}

/// The validated, normalized graph. Queries that need kind or adjacency indexes
/// build them from the stored rows on first use.
#[derive(Debug, Clone, Default)]
pub struct SemanticGraphStore {
    library_calls: Vec<LibraryCall>,
    nodes: Vec<SemanticNodeFact>,
    edges: Vec<SemanticEdgeFact>,
    constraints: Vec<ConstraintFact>,
    indexes: OnceLock<SemanticGraphIndexes>,
}

#[derive(Debug, Clone, Default)]
struct SemanticGraphIndexes {
    nodes_by_kind: BTreeMap<&'static str, Vec<usize>>,
    edges_by_kind: BTreeMap<EdgeKind, Vec<usize>>,
    constraints_by_kind: BTreeMap<&'static str, Vec<usize>>,
    /// Forward/outgoing adjacency: edge source node -> edge IDs leaving it.
    outgoing: BTreeMap<SemanticNodeId, Vec<SemanticEdgeId>>,
    /// Backward/incoming adjacency: edge target node -> edge IDs entering it.
    incoming: BTreeMap<SemanticNodeId, Vec<SemanticEdgeId>>,
}

impl SemanticGraphStore {
    /// Normalizes the rows and validates every edge and constraint node reference.
    pub fn from_output(
        output: SemanticGraphOutput,
        interner: &StableKeyInterner,
    ) -> Result<Self, AnalysisError> {
        Self::from_normalized_output(output.normalized(interner), interner)
    }

    pub fn from_normalized_output(
        output: SemanticGraphOutput,
        interner: &StableKeyInterner,
    ) -> Result<Self, AnalysisError> {
        output.validate_normalized_references(interner)?;
        Ok(Self {
            library_calls: output.library_calls,
            nodes: output.nodes,
            edges: output.edges,
            constraints: output.constraints,
            indexes: OnceLock::new(),
        })
    }

    fn indexes(&self) -> &SemanticGraphIndexes {
        self.indexes.get_or_init(|| {
            let mut indexes = SemanticGraphIndexes::default();
            // The rows are already in stable order, including within each index entry.
            for (index, node) in self.nodes.iter().enumerate() {
                indexes
                    .nodes_by_kind
                    .entry(node.kind.as_str())
                    .or_default()
                    .push(index);
            }
            for (index, edge) in self.edges.iter().enumerate() {
                indexes
                    .edges_by_kind
                    .entry(edge.kind)
                    .or_default()
                    .push(index);
                indexes
                    .outgoing
                    .entry(edge.source)
                    .or_default()
                    .push(edge.id);
                indexes
                    .incoming
                    .entry(edge.target)
                    .or_default()
                    .push(edge.id);
            }
            for (index, constraint) in self.constraints.iter().enumerate() {
                indexes
                    .constraints_by_kind
                    .entry(constraint.kind.as_str())
                    .or_default()
                    .push(index);
            }
            indexes
        })
    }

    pub fn nodes(&self) -> &[SemanticNodeFact] {
        &self.nodes
    }

    pub fn edges(&self) -> &[SemanticEdgeFact] {
        &self.edges
    }

    pub fn nodes_for_kind(&self, kind: &NodeKind) -> &[usize] {
        self.indexes()
            .nodes_by_kind
            .get(kind.as_str())
            .map_or(&[], Vec::as_slice)
    }

    pub fn edges_for_kind(&self, kind: EdgeKind) -> &[usize] {
        self.indexes()
            .edges_by_kind
            .get(&kind)
            .map_or(&[], Vec::as_slice)
    }

    /// Outgoing (forward) adjacency: the edge IDs whose `source` is `node`.
    pub fn outgoing_edges(&self, node: SemanticNodeId) -> &[SemanticEdgeId] {
        self.indexes()
            .outgoing
            .get(&node)
            .map_or(&[], Vec::as_slice)
    }

    /// Incoming (backward) adjacency: the edge IDs whose `target` is `node`. This
    /// is the index the unified solver's reachability/RTA fixpoint traverses.
    pub fn incoming_edges(&self, node: SemanticNodeId) -> &[SemanticEdgeId] {
        self.indexes()
            .incoming
            .get(&node)
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn library_calls(&self) -> &[LibraryCall] {
        &self.library_calls
    }

    pub fn constraints(&self) -> &[ConstraintFact] {
        &self.constraints
    }

    /// Indices into [`Self::constraints`] for every constraint of the given kind
    /// tag (the `ConstraintKind::as_str()` snake_case label).
    pub fn constraints_for_kind(&self, kind: &ConstraintKind) -> &[usize] {
        self.indexes()
            .constraints_by_kind
            .get(kind.as_str())
            .map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::ids::{CallSiteId, ObjectTokenId, SemanticConstraintId};
    use crate::analysis_neutral::points_to::facts::{PointsToPrecision, PointsToStatus};
    use crate::analysis_neutral::semantic_graph::facts::SemanticPrecision;
    use crate::internal_core::{FunctionId, stable_key_for_test, test_stable_key_interner};

    fn node(id: u64, kind: NodeKind, stable_key: &str) -> SemanticNodeFact {
        SemanticNodeFact {
            id: SemanticNodeId(id),
            kind,
            precision: SemanticPrecision::SetupAware,
            stable_key: stable_key_for_test(stable_key),
        }
    }

    fn edge(
        id: u64,
        source: u64,
        target: u64,
        kind: EdgeKind,
        stable_key: &str,
    ) -> SemanticEdgeFact {
        SemanticEdgeFact {
            id: SemanticEdgeId(id),
            source: SemanticNodeId(source),
            target: SemanticNodeId(target),
            kind,
            precision: SemanticPrecision::Conservative,
            stable_key: stable_key_for_test(stable_key),
        }
    }

    fn constraint(id: u64, kind: ConstraintKind, stable_key: &str) -> ConstraintFact {
        ConstraintFact {
            id: SemanticConstraintId(id),
            kind,
            status: PointsToStatus::Present,
            precision: PointsToPrecision::FlowInsensitive,
            stable_key: stable_key_for_test(stable_key),
        }
    }

    fn sample_output() -> SemanticGraphOutput {
        // Two nodes and one edge from node-A (source) to node-B (target), plus one
        // CallConstraint anchored at node-B.
        SemanticGraphOutput {
            library_calls: Vec::new(),
            nodes: vec![
                node(
                    0,
                    NodeKind::Function(FunctionId::from_raw(1)),
                    "node|function|a",
                ),
                node(1, NodeKind::Callsite(CallSiteId(2)), "node|callsite|b"),
            ],
            edges: vec![edge(0, 0, 1, EdgeKind::Call, "edge|call|a|b")],
            constraints: vec![constraint(
                0,
                ConstraintKind::call_at(SemanticNodeId(1)),
                "constraint|call_constraint|b",
            )],
        }
    }

    #[test]
    fn normalized_assigns_dense_ids_after_stable_key_sort() {
        let normalized = SemanticGraphOutput {
            library_calls: Vec::new(),
            nodes: vec![
                node(99, NodeKind::Callsite(CallSiteId(2)), "node|callsite|z"),
                node(
                    7,
                    NodeKind::Function(FunctionId::from_raw(1)),
                    "node|function|a",
                ),
            ],
            edges: Vec::new(),
            constraints: Vec::new(),
        }
        .normalized(&test_stable_key_interner());
        // Sorted by stable_key: "node|callsite|z" < "node|function|a" ('c' < 'f'),
        // so the callsite node sorts first and is assigned dense id 0, regardless of
        // its larger pre-sort id (99). Dense IDs are assigned only after the sort.
        assert_eq!(
            test_stable_key_interner()
                .resolve(normalized.nodes[0].stable_key)
                .as_ref(),
            "node|callsite|z"
        );
        assert_eq!(normalized.nodes[0].id, SemanticNodeId(0));
        assert_eq!(
            test_stable_key_interner()
                .resolve(normalized.nodes[1].stable_key)
                .as_ref(),
            "node|function|a"
        );
        assert_eq!(normalized.nodes[1].id, SemanticNodeId(1));
    }

    #[test]
    fn normalized_is_shuffle_stable() {
        let base = sample_output();
        // Clone and shuffle node + edge row order.
        let mut shuffled = base.clone();
        shuffled.nodes.reverse();
        shuffled.edges.reverse();

        let interner = test_stable_key_interner();
        let a = base.normalized(&interner);
        let b = shuffled.normalized(&interner);

        // Byte-identical serialized output under shuffle: serialize node and edge
        // vectors (dense `id` is `#[serde(skip)]`, so this captures kind/precision/
        // stable_key/endpoints).
        assert_eq!(a.nodes, b.nodes);
        assert_eq!(a.edges, b.edges);
        // The dense IDs assigned are identical too.
        assert_eq!(
            a.nodes.iter().map(|n| n.id).collect::<Vec<_>>(),
            b.nodes.iter().map(|n| n.id).collect::<Vec<_>>()
        );
        assert_eq!(
            a.edges.iter().map(|e| e.id).collect::<Vec<_>>(),
            b.edges.iter().map(|e| e.id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn from_output_builds_deterministic_kind_indexes() {
        let store = SemanticGraphStore::from_output(sample_output(), &test_stable_key_interner())
            .expect("store");
        assert_eq!(store.nodes().len(), 2);
        assert_eq!(store.edges().len(), 1);
        assert_eq!(
            store
                .nodes_for_kind(&NodeKind::Function(FunctionId::from_raw(0)))
                .len(),
            1
        );
        assert_eq!(
            store
                .nodes_for_kind(&NodeKind::Callsite(CallSiteId(0)))
                .len(),
            1
        );
        assert!(
            store
                .nodes_for_kind(&NodeKind::AbstractObject(ObjectTokenId(0)))
                .is_empty()
        );
        assert_eq!(store.edges_for_kind(EdgeKind::Call).len(), 1);
        assert!(store.edges_for_kind(EdgeKind::Flow).is_empty());
    }

    #[test]
    fn incoming_adjacency_is_built_and_consistent_with_outgoing() {
        let interner = test_stable_key_interner();
        let store = SemanticGraphStore::from_output(sample_output(), &interner).expect("store");

        // Resolve the dense node ids after normalization by stable key.
        let source = store
            .nodes()
            .iter()
            .find(|n| interner.resolve(n.stable_key).as_ref() == "node|function|a")
            .expect("source node")
            .id;
        let target = store
            .nodes()
            .iter()
            .find(|n| interner.resolve(n.stable_key).as_ref() == "node|callsite|b")
            .expect("target node")
            .id;
        let edge_id = store.edges()[0].id;

        // The source node's outgoing entry contains the edge id, and the target
        // node's incoming entry contains the SAME edge id — the two indexes mirror
        // each other for this fixture edge.
        assert_eq!(store.outgoing_edges(source), &[edge_id]);
        assert_eq!(store.incoming_edges(target), &[edge_id]);
        // The target has no outgoing edges and the source has no incoming edges.
        assert!(store.outgoing_edges(target).is_empty());
        assert!(store.incoming_edges(source).is_empty());
    }

    #[test]
    fn from_output_rejects_dangling_edge_endpoint() {
        let output = SemanticGraphOutput {
            library_calls: Vec::new(),
            nodes: vec![node(
                0,
                NodeKind::Function(FunctionId::from_raw(1)),
                "node|function|a",
            )],
            // Edge targets node id 5 which does not resolve to a stored node.
            edges: vec![edge(0, 0, 5, EdgeKind::Call, "edge|call|a|missing")],
            constraints: Vec::new(),
        };
        let error = SemanticGraphStore::from_output(output, &test_stable_key_interner())
            .expect_err("dangling endpoint rejected");
        assert!(error.to_string().contains("dangling edge target"));
        assert!(error.to_string().contains("polint.semantic_graph"));
    }

    #[test]
    fn from_output_builds_constraints_by_kind_index() {
        let interner = test_stable_key_interner();
        let store = SemanticGraphStore::from_output(sample_output(), &interner).expect("store");
        assert_eq!(store.constraints().len(), 1);
        // The CallConstraint is indexed by its snake_case tag.
        assert_eq!(
            store
                .constraints_for_kind(&ConstraintKind::call_at(SemanticNodeId(0)))
                .len(),
            1
        );
        // A kind with no rows resolves to an empty slice.
        assert!(
            store
                .constraints_for_kind(&ConstraintKind::ModelEdge {
                    source: SemanticNodeId(0),
                    target: SemanticNodeId(1),
                    language: "typescript".to_string(),
                    scope: "src/app.ts".to_string(),
                    confidence: "heuristic".to_string(),
                    evidence: Vec::new(),
                })
                .is_empty()
        );
        // The stored constraint's callsite was remapped to the post-sort node id of
        // the callsite node (which sorts to index 0 since "node|callsite|b" <
        // "node|function|a").
        let callsite_node = store
            .nodes()
            .iter()
            .find(|n| interner.resolve(n.stable_key).as_ref() == "node|callsite|b")
            .expect("callsite node")
            .id;
        match &store.constraints()[0].kind {
            ConstraintKind::CallConstraint { callsite, .. } => {
                assert_eq!(*callsite, callsite_node);
            }
            other => panic!("expected call_constraint, got {other:?}"),
        }
    }

    #[test]
    fn normalized_constraints_are_shuffle_stable() {
        // Two constraints with distinct stable keys; shuffling input order must yield
        // byte-identical normalized output and identical dense IDs.
        let base = SemanticGraphOutput {
            library_calls: Vec::new(),
            nodes: vec![
                node(
                    0,
                    NodeKind::Function(FunctionId::from_raw(1)),
                    "node|function|a",
                ),
                node(1, NodeKind::Callsite(CallSiteId(2)), "node|callsite|b"),
            ],
            edges: Vec::new(),
            constraints: vec![
                constraint(
                    5,
                    ConstraintKind::call_at(SemanticNodeId(1)),
                    "constraint|call_constraint|b",
                ),
                constraint(
                    9,
                    ConstraintKind::CopyEdge {
                        dst: SemanticNodeId(0),
                        src: SemanticNodeId(1),
                    },
                    "constraint|copy_edge|a|b",
                ),
            ],
        };
        let mut shuffled = base.clone();
        shuffled.nodes.reverse();
        shuffled.constraints.reverse();

        let interner = test_stable_key_interner();
        let a = base.normalized(&interner);
        let b = shuffled.normalized(&interner);

        assert_eq!(a.constraints, b.constraints);
        assert_eq!(
            a.constraints.iter().map(|c| c.id).collect::<Vec<_>>(),
            b.constraints.iter().map(|c| c.id).collect::<Vec<_>>()
        );
        // Dense IDs were reassigned by index after the (stable_key, id) sort.
        assert_eq!(a.constraints[0].id, SemanticConstraintId(0));
        assert_eq!(a.constraints[1].id, SemanticConstraintId(1));
    }

    #[test]
    fn from_output_rejects_dangling_constraint_node_ref() {
        let output = SemanticGraphOutput {
            library_calls: Vec::new(),
            nodes: vec![node(
                0,
                NodeKind::Function(FunctionId::from_raw(1)),
                "node|function|a",
            )],
            edges: Vec::new(),
            // The CopyEdge references node id 7 which does not resolve to a stored
            // node.
            constraints: vec![constraint(
                0,
                ConstraintKind::CopyEdge {
                    dst: SemanticNodeId(0),
                    src: SemanticNodeId(7),
                },
                "constraint|copy_edge|a|missing",
            )],
        };
        let error = SemanticGraphStore::from_output(output, &test_stable_key_interner())
            .expect_err("dangling constraint ref rejected");
        assert!(error.to_string().contains("dangling constraint node"));
        assert!(error.to_string().contains("polint.semantic_graph"));
    }

    #[test]
    fn empty_output_builds_empty_store() {
        let store = SemanticGraphStore::from_output(
            SemanticGraphOutput::empty(),
            &test_stable_key_interner(),
        )
        .expect("empty store");
        assert!(store.nodes().is_empty());
        assert!(store.edges().is_empty());
        assert!(store.constraints().is_empty());
    }
}
