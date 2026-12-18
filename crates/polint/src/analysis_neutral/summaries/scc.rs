use std::collections::BTreeMap;

use serde::Serialize;

use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::calls::facts::CallTargetStatus;
use crate::internal_core::{
    FunctionId, StableKeyId, StableKeyInterner, sort_by_dyn, sort_by_stable_key_view_dyn,
};

// ---------------------------------------------------------------------------
// SCC types for summary scheduling from direct call targets
// ---------------------------------------------------------------------------

/// A strongly connected component in the summary call graph.
///
/// Members are sorted by their callable stable key for determinism (D-17).
/// When `is_recursive` is true, the SCC requires fixpoint iteration;
/// otherwise a single pass suffices (D-05).
/// In-memory SCC. `member_stable_keys` owns interned identities sorted by resolved
/// text at construction; do not serde this type (numeric ids). Use
/// [`SccSchedule::debug_info`] for resolved-text payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scc {
    /// Function IDs in this SCC, sorted by resolved stable-key text.
    pub members: Vec<FunctionId>,
    /// Stable keys corresponding to each member, sorted by resolved text.
    pub member_stable_keys: Vec<StableKeyId>,
    /// True if the SCC has mutual recursion or a self-call.
    pub is_recursive: bool,
    /// Number of members in this SCC.
    pub size: usize,
}

/// The complete SCC schedule for summary computation.
///
/// SCCs are stored in reverse topological order (D-04): leaf callees come
/// first so their summaries are available when callers are processed.
/// Independent SCCs at the same topological level are ordered by the
/// sorted stable keys of their members for determinism (D-17).
/// In-memory SCC schedule. Not a wire type — use [`SccSchedule::debug_info`] for
/// resolved-text serialization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SccSchedule {
    /// SCCs in reverse topological order (leaf callees first).
    pub sccs: Vec<Scc>,
    /// Total number of functions in the schedule.
    pub total_functions: usize,
    /// Total number of SCCs.
    pub total_sccs: usize,
    /// Number of recursive SCCs (multi-member or self-calling).
    pub recursive_scc_count: usize,
    /// Size of the largest SCC.
    pub max_scc_size: usize,
}

/// Debug/trace information for SCC scheduling (D-14).
#[derive(Clone, Debug, Serialize)]
pub struct SccScheduleDebug {
    /// Total number of SCCs discovered.
    pub total_sccs: usize,
    /// Total number of functions processed.
    pub total_functions: usize,
    /// Number of recursive SCCs.
    pub recursive_scc_count: usize,
    /// Size of the largest SCC.
    pub max_scc_size: usize,
    /// Sizes of each SCC in processing order.
    pub scc_sizes: Vec<usize>,
    /// Resolved stable-key text of members in each SCC, in processing order.
    pub processing_order: Vec<Vec<String>>,
}

impl SccSchedule {
    /// Extracts debug/trace summary statistics per D-14.
    pub fn debug_info(&self, interner: &StableKeyInterner) -> SccScheduleDebug {
        let view = interner.read_view();
        SccScheduleDebug {
            total_sccs: self.total_sccs,
            total_functions: self.total_functions,
            recursive_scc_count: self.recursive_scc_count,
            max_scc_size: self.max_scc_size,
            scc_sizes: self.sccs.iter().map(|scc| scc.size).collect(),
            processing_order: self
                .sccs
                .iter()
                .map(|scc| {
                    scc.member_stable_keys
                        .iter()
                        .map(|&key| view.text(key).to_string())
                        .collect()
                })
                .collect(),
        }
    }
}

pub fn resolved_member_keys(interner: &StableKeyInterner, keys: &[StableKeyId]) -> Vec<String> {
    let view = interner.read_view();
    keys.iter().map(|&key| view.text(key).to_string()).collect()
}

const UNVISITED_NODE: u32 = u32::MAX;

fn pack_edge(caller: u32, callee: u32) -> u64 {
    (u64::from(caller) << 32) | u64::from(callee)
}

fn unpack_edge(edge: u64) -> (u32, u32) {
    ((edge >> 32) as u32, edge as u32)
}

/// Compact CSR directed graph over dense node indices `0..node_count`.
///
/// Outgoing neighbor slices are sorted and deduplicated, and self-loops are
/// tracked separately in `has_self_edge` so SCC traversal and longest-path
/// component ranking operate on a deterministic simple directed graph.
struct CompactCallGraph {
    offsets: Vec<usize>,
    targets: Vec<u32>,
    has_self_edge: Vec<bool>,
}

impl CompactCallGraph {
    fn from_packed_edges(node_count: usize, mut edges: Vec<u64>) -> Self {
        let mut has_self_edge = vec![false; node_count];
        edges.retain(|&packed| {
            let (caller, callee) = unpack_edge(packed);
            debug_assert!((caller as usize) < node_count);
            debug_assert!((callee as usize) < node_count);
            if caller == callee {
                has_self_edge[caller as usize] = true;
                false
            } else {
                true
            }
        });

        edges.sort_unstable();
        edges.dedup();

        let mut offsets = vec![0_usize; node_count + 1];
        let mut targets = Vec::with_capacity(edges.len());
        for &packed in &edges {
            let (caller, callee) = unpack_edge(packed);
            offsets[caller as usize + 1] += 1;
            targets.push(callee);
        }
        for idx in 0..node_count {
            offsets[idx + 1] += offsets[idx];
        }

        Self {
            offsets,
            targets,
            has_self_edge,
        }
    }

    fn node_count(&self) -> usize {
        self.has_self_edge.len()
    }

    fn neighbors(&self, node: u32) -> &[u32] {
        let idx = node as usize;
        &self.targets[self.offsets[idx]..self.offsets[idx + 1]]
    }
}

struct TarjanResult {
    /// Strongly connected components in reverse topological order (sink callees first).
    sccs: Vec<Vec<u32>>,
    /// Maps each dense node index `0..node_count` to its component index in `sccs`.
    scc_of_node: Vec<u32>,
}

/// Iterative, stack-safe Tarjan's strongly connected components algorithm.
///
/// Uses an explicit heap-allocated DFS frame stack so deeply nested call chains
/// cannot overflow the OS thread stack. Emits components in reverse topological
/// order so every cross-component edge `caller -> callee` satisfies
/// `scc_of_node[callee] < scc_of_node[caller]`.
fn tarjan_scc_iterative(graph: &CompactCallGraph) -> TarjanResult {
    struct Frame {
        node: u32,
        next_edge: usize,
    }

    let node_count = graph.node_count();
    assert!(
        node_count < UNVISITED_NODE as usize,
        "summary call graph exceeds u32 node capacity"
    );

    let mut next_index: u32 = 0;
    let mut disc = vec![UNVISITED_NODE; node_count];
    let mut low = vec![0_u32; node_count];
    let mut on_stack = vec![false; node_count];
    let mut tarjan_stack: Vec<u32> = Vec::with_capacity(node_count.min(1024));
    let mut call_stack: Vec<Frame> = Vec::with_capacity(node_count.min(1024));
    let mut sccs: Vec<Vec<u32>> = Vec::new();
    let mut scc_of_node = vec![0_u32; node_count];

    for start in 0..node_count {
        if disc[start] != UNVISITED_NODE {
            continue;
        }

        disc[start] = next_index;
        low[start] = next_index;
        next_index += 1;
        tarjan_stack.push(start as u32);
        on_stack[start] = true;
        call_stack.push(Frame {
            node: start as u32,
            next_edge: graph.offsets[start],
        });

        while let Some(frame) = call_stack.last_mut() {
            let v = frame.node as usize;
            let edge_idx = frame.next_edge;
            let end = graph.offsets[v + 1];

            if edge_idx < end {
                frame.next_edge = edge_idx + 1;
                let w = graph.targets[edge_idx] as usize;

                if disc[w] == UNVISITED_NODE {
                    disc[w] = next_index;
                    low[w] = next_index;
                    next_index += 1;
                    tarjan_stack.push(w as u32);
                    on_stack[w] = true;
                    call_stack.push(Frame {
                        node: w as u32,
                        next_edge: graph.offsets[w],
                    });
                } else if on_stack[w] {
                    low[v] = low[v].min(disc[w]);
                }
            } else {
                call_stack.pop();

                if low[v] == disc[v] {
                    let scc_id = sccs.len() as u32;
                    let mut members = Vec::new();
                    while let Some(member) = tarjan_stack.pop() {
                        on_stack[member as usize] = false;
                        scc_of_node[member as usize] = scc_id;
                        members.push(member);
                        if member as usize == v {
                            break;
                        }
                    }
                    sccs.push(members);
                }

                if let Some(parent) = call_stack.last() {
                    let p = parent.node as usize;
                    low[p] = low[p].min(low[v]);
                }
            }
        }
    }

    TarjanResult { sccs, scc_of_node }
}

/// Computes callee-first longest-path ranks on the SCC condensation DAG.
///
/// Because `tarjan.sccs` is emitted in reverse topological order, every
/// cross-component callee has a strictly smaller index than its caller, so one
/// forward pass computes the exact longest path from each component to any sink.
fn compute_scc_ranks(graph: &CompactCallGraph, tarjan: &TarjanResult) -> Vec<usize> {
    let mut ranks = vec![0_usize; tarjan.sccs.len()];
    for (scc_idx, members) in tarjan.sccs.iter().enumerate() {
        let mut rank = 0_usize;
        for &node in members {
            for &callee in graph.neighbors(node) {
                let callee_scc = tarjan.scc_of_node[callee as usize] as usize;
                if callee_scc != scc_idx {
                    debug_assert!(
                        callee_scc < scc_idx,
                        "Tarjan SCCs must be emitted in reverse topological order"
                    );
                    rank = rank.max(ranks[callee_scc] + 1);
                }
            }
        }
        ranks[scc_idx] = rank;
    }
    ranks
}

/// Computes the SCC schedule from direct call target facts in the analysis host.
///
/// Steps:
/// 1. Collect functions that have at least one `SummaryFact`.
/// 2. Build a compact deterministic call graph from resolved, in-set `CallStore` targets.
/// 3. Run an iterative Tarjan's SCC traversal on the graph.
/// 4. Sort members within each SCC by resolved stable-key text and classify recursion.
/// 5. Order SCCs by callee-first longest-path component rank and resolved member keys.
pub fn compute_scc_schedule(db: &impl AnalysisHost) -> SccSchedule {
    let interner = db.stable_key_interner();
    // Step 1: Collect unique summarized FunctionIds along with the first
    // observed callable_stable_key for each function.
    let summary_store = db.summary_store();

    let mut function_stable_keys: BTreeMap<FunctionId, StableKeyId> = BTreeMap::new();
    for fact in summary_store.all_summaries() {
        function_stable_keys
            .entry(fact.function)
            .or_insert(fact.callable_stable_key);
    }

    if function_stable_keys.is_empty() {
        return SccSchedule {
            sccs: Vec::new(),
            total_functions: 0,
            total_sccs: 0,
            recursive_scc_count: 0,
            max_scc_size: 0,
        };
    }

    let node_count = function_stable_keys.len();
    assert!(
        node_count < UNVISITED_NODE as usize,
        "summary call graph exceeds u32 node capacity"
    );
    let functions: Vec<FunctionId> = function_stable_keys.keys().copied().collect();
    let mut stable_keys: Vec<StableKeyId> = Vec::with_capacity(node_count);
    for &func_id in &functions {
        let stable_key = function_stable_keys
            .get(&func_id)
            .copied()
            .unwrap_or_else(|| interner.intern(format!("<unknown:{}>", func_id.0)));
        stable_keys.push(stable_key);
    }

    // Step 2: Collect resolved, in-set call edges as packed `(caller, callee)` pairs.
    let mut raw_edges: Vec<u64> = Vec::new();
    {
        let call_store = db.calls_store();
        for target in call_store.targets() {
            if target.status != CallTargetStatus::Resolved {
                continue;
            }
            let Some(target_func) = target.target_function else {
                continue;
            };
            let Ok(caller_idx) = functions.binary_search(&target.caller) else {
                continue;
            };
            let Ok(callee_idx) = functions.binary_search(&target_func) else {
                continue;
            };
            raw_edges.push(pack_edge(caller_idx as u32, callee_idx as u32));
        }
    }

    build_scc_schedule(&interner, &functions, &stable_keys, raw_edges)
}

/// Non-generic core that builds the compact call graph, computes Tarjan SCCs
/// and longest-path component ranks, and returns the deterministic schedule.
fn build_scc_schedule(
    interner: &StableKeyInterner,
    functions: &[FunctionId],
    stable_keys: &[StableKeyId],
    raw_edges: Vec<u64>,
) -> SccSchedule {
    let graph = CompactCallGraph::from_packed_edges(functions.len(), raw_edges);

    // Step 3: Compute SCCs via iterative, stack-safe Tarjan's algorithm and
    // derive callee-first longest-path ranks on the condensation DAG.
    let tarjan = tarjan_scc_iterative(&graph);
    let ranks = compute_scc_ranks(&graph, &tarjan);

    // Step 4 & 5: Build Scc structs with sorted members, classify recursion,
    // and order components by (rank, resolved member stable-key texts).
    let keys = interner.read_view();
    let mut ranked_sccs: Vec<(usize, Scc)> = Vec::with_capacity(tarjan.sccs.len());
    let mut total_functions = 0_usize;
    let mut recursive_scc_count = 0_usize;
    let mut max_scc_size = 0_usize;

    for (scc_idx, raw_scc) in tarjan.sccs.iter().enumerate() {
        let (members, member_stable_keys, is_recursive) = if raw_scc.len() == 1 {
            let idx = raw_scc[0] as usize;
            (
                vec![functions[idx]],
                vec![stable_keys[idx]],
                graph.has_self_edge[idx],
            )
        } else {
            let mut pairs: Vec<(FunctionId, StableKeyId)> = raw_scc
                .iter()
                .map(|&node_idx| {
                    let idx = node_idx as usize;
                    (functions[idx], stable_keys[idx])
                })
                .collect();

            sort_by_stable_key_view_dyn(
                &keys,
                &mut pairs,
                |&(_, key)| key,
                |left, right| left.0.cmp(&right.0),
            );

            let mut member_stable_keys = Vec::with_capacity(pairs.len());
            let mut members = Vec::with_capacity(pairs.len());
            for (func_id, key) in pairs {
                members.push(func_id);
                member_stable_keys.push(key);
            }
            (members, member_stable_keys, true)
        };

        let size = members.len();
        if is_recursive {
            recursive_scc_count += 1;
        }
        total_functions += size;
        if size > max_scc_size {
            max_scc_size = size;
        }

        ranked_sccs.push((
            ranks[scc_idx],
            Scc {
                members,
                member_stable_keys,
                is_recursive,
                size,
            },
        ));
    }

    sort_by_dyn(&mut ranked_sccs, |left, right| {
        left.0.cmp(&right.0).then_with(|| {
            let left_keys = left.1.member_stable_keys.iter().map(|&key| keys.text(key));
            let right_keys = right.1.member_stable_keys.iter().map(|&key| keys.text(key));
            left_keys
                .cmp(right_keys)
                .then_with(|| left.1.members.cmp(&right.1.members))
        })
    });
    drop(keys);

    let sccs: Vec<Scc> = ranked_sccs.into_iter().map(|(_, scc)| scc).collect();

    SccSchedule {
        total_sccs: sccs.len(),
        sccs,
        total_functions,
        recursive_scc_count,
        max_scc_size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::LocalAnalysisDb;
    use crate::analysis_neutral::calls::facts::{
        CallAlgorithm, CallCallee, CallEdgeKind, CallPrecision, CallProvenance, CallSiteFact,
        CallSyntaxKind, CallTargetFact, CallTargetStatus,
    };
    use crate::analysis_neutral::calls::store::CallOutput;
    use crate::analysis_neutral::ids::SummaryId;
    use crate::analysis_neutral::ids::{CallSiteId, CallTargetId, MirBodyId, MirOpId};
    use crate::analysis_neutral::summaries::facts::{
        SummaryDomainKind, SummaryPrecision, SummaryProvenance, SummaryStatus,
    };
    use crate::analysis_neutral::summaries::store::SummaryOutput;
    use crate::internal_core::{FileId, Language, Span, stable_key_for_test};

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    fn span() -> Span {
        Span::point(FileId::from_raw(1), 1, 1)
    }

    /// Create a minimal SummaryFact for a function.
    fn summary_fact(
        function_id: u64,
        callable_key: &str,
    ) -> crate::analysis_neutral::summaries::facts::SummaryFact {
        crate::analysis_neutral::summaries::facts::SummaryFact {
            id: SummaryId(0),
            callable_stable_key: stable_key_for_test(callable_key),
            function: FunctionId::from_raw(function_id),
            domain: SummaryDomainKind::ControlEffects,
            status: SummaryStatus::Present,
            precision: SummaryPrecision::Local,
            provenance: SummaryProvenance::NativeLocal,
            payload_digest: format!("digest:{callable_key}"),
            tito_flows: Vec::new(),
            stable_key: stable_key_for_test(&format!("summary:control_effects:{callable_key}")),
        }
    }

    /// Create a call site for a caller.
    fn call_site(id: u64, caller: u64) -> CallSiteFact {
        CallSiteFact {
            in_throw: false,
            id: CallSiteId(id),
            language: Language::TypeScript,
            file: FileId::from_raw(1),
            caller: FunctionId::from_raw(caller),
            owner_symbol: None,
            body: MirBodyId(caller),
            operation: MirOpId(id),
            span: span(),
            kind: CallSyntaxKind::Function,
            callee: CallCallee::Identifier {
                reference: None,
                name: format!("call_{id}"),
            },
            receiver: None,
            arguments: Vec::new(),
            result: None,
            status: CallTargetStatus::Resolved,
            precision: CallPrecision::Exact,
            stable_key: crate::internal_core::StableKeyId(id as u32),
        }
    }

    /// Create a resolved call target from caller to callee.
    fn call_target(id: u64, site_id: u64, caller: u64, target_func: u64) -> CallTargetFact {
        CallTargetFact {
            id: CallTargetId(id),
            site: CallSiteId(site_id),
            caller: FunctionId::from_raw(caller),
            target_function: Some(FunctionId::from_raw(target_func)),
            target_symbol: None,
            synthetic_target: None,
            edge_kind: CallEdgeKind::Direct,
            algorithm: CallAlgorithm::DirectReference,
            status: CallTargetStatus::Resolved,
            reason: None,
            provenance: CallProvenance::Native,
            precision: CallPrecision::Exact,
            stable_key: crate::internal_core::StableKeyId(id as u32),
        }
    }

    /// Build an LocalAnalysisDb with the given summaries and call edges.
    fn build_db(
        summaries: Vec<crate::analysis_neutral::summaries::facts::SummaryFact>,
        sites: Vec<CallSiteFact>,
        targets: Vec<CallTargetFact>,
    ) -> LocalAnalysisDb {
        let mut db = LocalAnalysisDb::new();

        db.replace_summary_facts(SummaryOutput {
            summaries,
            events: Vec::new(),
        });

        db.replace_call_facts(CallOutput {
            sites,
            targets,
            unresolved: Vec::new(),
        })
        .expect("call output should be valid");

        db
    }

    fn member_texts(interner: &StableKeyInterner, scc: &Scc) -> Vec<String> {
        resolved_member_keys(interner, &scc.member_stable_keys)
    }

    // -----------------------------------------------------------------------
    // Test (a): Empty LocalAnalysisDb produces SccSchedule with 0 SCCs
    // -----------------------------------------------------------------------

    #[test]
    fn empty_db_produces_empty_schedule() {
        let db = LocalAnalysisDb::new();
        let schedule = compute_scc_schedule(&db);

        assert_eq!(schedule.total_sccs, 0);
        assert_eq!(schedule.total_functions, 0);
        assert_eq!(schedule.recursive_scc_count, 0);
        assert_eq!(schedule.max_scc_size, 0);
        assert!(schedule.sccs.is_empty());
    }

    // -----------------------------------------------------------------------
    // Test (b): Chain A->B->C produces SCCs [C], [B], [A] in that order
    // -----------------------------------------------------------------------

    #[test]
    fn chain_call_graph_produces_reverse_topological_sccs() {
        // Functions: A(1) -> B(2) -> C(3)
        let summaries = vec![
            summary_fact(1, "func::a"),
            summary_fact(2, "func::b"),
            summary_fact(3, "func::c"),
        ];

        let sites = vec![
            call_site(1, 1), // A calls something
            call_site(2, 2), // B calls something
        ];

        let targets = vec![
            call_target(1, 1, 1, 2), // A -> B
            call_target(2, 2, 2, 3), // B -> C
        ];

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = compute_scc_schedule(&db);

        assert_eq!(schedule.total_sccs, 3);
        assert_eq!(schedule.total_functions, 3);
        assert_eq!(schedule.recursive_scc_count, 0);
        assert_eq!(schedule.max_scc_size, 1);

        // Verify reverse topological order: C first, then B, then A
        assert_eq!(member_texts(&interner, &schedule.sccs[0]), vec!["func::c"]);
        assert_eq!(member_texts(&interner, &schedule.sccs[1]), vec!["func::b"]);
        assert_eq!(member_texts(&interner, &schedule.sccs[2]), vec!["func::a"]);

        // None are recursive
        for scc in &schedule.sccs {
            assert!(!scc.is_recursive);
            assert_eq!(scc.size, 1);
        }
    }

    // -----------------------------------------------------------------------
    // Test (c): Self-calling function produces a recursive SCC of size 1
    // -----------------------------------------------------------------------

    #[test]
    fn self_call_produces_recursive_scc() {
        let summaries = vec![summary_fact(1, "func::recursive")];

        let sites = vec![call_site(1, 1)];
        let targets = vec![call_target(1, 1, 1, 1)]; // self-call

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = compute_scc_schedule(&db);

        assert_eq!(schedule.total_sccs, 1);
        assert_eq!(schedule.total_functions, 1);
        assert_eq!(schedule.recursive_scc_count, 1);
        assert_eq!(schedule.max_scc_size, 1);

        let scc = &schedule.sccs[0];
        assert!(scc.is_recursive);
        assert_eq!(scc.size, 1);
        assert_eq!(member_texts(&interner, scc), vec!["func::recursive"]);
    }

    // -----------------------------------------------------------------------
    // Test (d): Independent functions are scheduled in sorted stable-key order
    // -----------------------------------------------------------------------

    #[test]
    fn independent_functions_sorted_by_stable_key() {
        // Three functions with no call edges between them.
        // Stable keys are intentionally out of alphabetical order in input.
        let summaries = vec![
            summary_fact(3, "func::zebra"),
            summary_fact(1, "func::alpha"),
            summary_fact(2, "func::middle"),
        ];

        let db = build_db(summaries, Vec::new(), Vec::new());
        let interner = db.stable_key_interner();
        let schedule = compute_scc_schedule(&db);

        assert_eq!(schedule.total_sccs, 3);
        assert_eq!(schedule.total_functions, 3);
        assert_eq!(schedule.recursive_scc_count, 0);

        let keys: Vec<String> = schedule
            .sccs
            .iter()
            .map(|scc| member_texts(&interner, scc)[0].clone())
            .collect();

        assert_eq!(
            keys,
            vec![
                "func::alpha".to_string(),
                "func::middle".to_string(),
                "func::zebra".to_string()
            ],
            "independent SCCs must be sorted by stable key"
        );
    }

    // -----------------------------------------------------------------------
    // Additional: debug_info returns correct summary statistics
    // -----------------------------------------------------------------------

    #[test]
    fn debug_info_extracts_correct_statistics() {
        // A->B (chain) + C (self-recursive) + D (independent)
        let summaries = vec![
            summary_fact(1, "func::a"),
            summary_fact(2, "func::b"),
            summary_fact(3, "func::c"),
            summary_fact(4, "func::d"),
        ];

        let sites = vec![
            call_site(1, 1), // A calls B
            call_site(2, 3), // C calls C
        ];

        let targets = vec![
            call_target(1, 1, 1, 2), // A -> B
            call_target(2, 2, 3, 3), // C -> C (self)
        ];

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = compute_scc_schedule(&db);
        let debug = schedule.debug_info(&interner);

        assert_eq!(debug.total_sccs, schedule.total_sccs);
        assert_eq!(debug.total_functions, 4);
        assert_eq!(debug.recursive_scc_count, 1);
        assert_eq!(debug.max_scc_size, 1);
        assert_eq!(debug.scc_sizes.len(), schedule.total_sccs);
        assert_eq!(debug.processing_order.len(), schedule.total_sccs);

        // Each processing_order entry should have the stable keys
        for (i, keys) in debug.processing_order.iter().enumerate() {
            assert_eq!(keys, &member_texts(&interner, &schedule.sccs[i]));
        }
    }

    // -----------------------------------------------------------------------
    // Additional: Mutual recursion forms single SCC
    // -----------------------------------------------------------------------

    #[test]
    fn mutual_recursion_forms_single_scc() {
        // A -> B, B -> A
        let summaries = vec![summary_fact(1, "func::a"), summary_fact(2, "func::b")];

        let sites = vec![call_site(1, 1), call_site(2, 2)];

        let targets = vec![
            call_target(1, 1, 1, 2), // A -> B
            call_target(2, 2, 2, 1), // B -> A
        ];

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = compute_scc_schedule(&db);

        assert_eq!(schedule.total_sccs, 1);
        assert_eq!(schedule.total_functions, 2);
        assert_eq!(schedule.recursive_scc_count, 1);
        assert_eq!(schedule.max_scc_size, 2);

        let scc = &schedule.sccs[0];
        assert!(scc.is_recursive);
        assert_eq!(scc.size, 2);
        // Members sorted by stable key
        assert_eq!(member_texts(&interner, scc), vec!["func::a", "func::b"]);
    }

    // -----------------------------------------------------------------------
    // Additional: Unresolved targets are excluded from edges
    // -----------------------------------------------------------------------

    #[test]
    fn unresolved_targets_are_excluded() {
        let summaries = vec![summary_fact(1, "func::a"), summary_fact(2, "func::b")];

        let sites = vec![call_site(1, 1)];

        let mut target = call_target(1, 1, 1, 2);
        target.status = CallTargetStatus::Unresolved; // Should be excluded

        let db = build_db(summaries, sites, vec![target]);
        let schedule = compute_scc_schedule(&db);

        // No edges => 2 independent SCCs, neither recursive
        assert_eq!(schedule.total_sccs, 2);
        assert_eq!(schedule.recursive_scc_count, 0);
    }

    // -----------------------------------------------------------------------
    // Additional: Targets to functions outside the summary set are excluded
    // -----------------------------------------------------------------------

    #[test]
    fn targets_outside_summary_set_excluded() {
        // Only func::a has a summary; func::b does not.
        let summaries = vec![summary_fact(1, "func::a")];

        let sites = vec![call_site(1, 1)];
        let targets = vec![call_target(1, 1, 1, 2)]; // A -> B, but B has no summary

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = compute_scc_schedule(&db);

        assert_eq!(schedule.total_sccs, 1);
        assert_eq!(schedule.total_functions, 1);
        assert_eq!(schedule.recursive_scc_count, 0);

        let scc = &schedule.sccs[0];
        assert!(!scc.is_recursive);
        assert_eq!(member_texts(&interner, scc), vec!["func::a"]);
    }

    // -----------------------------------------------------------------------
    // Additional: SccSchedule serializes cleanly
    // -----------------------------------------------------------------------

    #[test]
    fn schedule_debug_info_serializes_resolved_text() {
        let summaries = vec![summary_fact(1, "func::a"), summary_fact(2, "func::b")];
        let db = build_db(summaries, Vec::new(), Vec::new());
        let interner = db.stable_key_interner();
        let schedule = compute_scc_schedule(&db);

        let debug_json =
            serde_json::to_string(&schedule.debug_info(&interner)).expect("debug should serialize");
        assert!(debug_json.contains("func::a"));
        assert!(debug_json.contains("func::b"));
        assert!(debug_json.contains("total_sccs"));
        assert!(debug_json.contains("processing_order"));
    }

    #[test]
    fn reverse_intern_order_preserves_member_text_order() {
        let forward = crate::internal_core::StableKeyInterner::default();
        let reverse = crate::internal_core::StableKeyInterner::default();
        let fa = forward.intern("func::a");
        let fb = forward.intern("func::b");
        let rb = reverse.intern("func::b");
        let ra = reverse.intern("func::a");
        assert_ne!(fa.0, ra.0);

        let mut forward_keys = vec![fb, fa];
        let mut reverse_keys = vec![ra, rb];
        forward_keys.sort_by_key(|key| forward.resolve(*key));
        reverse_keys.sort_by_key(|key| reverse.resolve(*key));
        assert_eq!(
            resolved_member_keys(&forward, &forward_keys),
            resolved_member_keys(&reverse, &reverse_keys)
        );
        assert_eq!(
            resolved_member_keys(&forward, &forward_keys),
            vec!["func::a".to_string(), "func::b".to_string()]
        );
    }

    // -----------------------------------------------------------------------
    // Reference Tarjan + fixpoint-rank oracle and differential test suite
    // -----------------------------------------------------------------------

    fn call_site_interned(id: u64, caller: u64) -> CallSiteFact {
        let mut site = call_site(id, caller);
        site.stable_key = stable_key_for_test("scc_test_site");
        site
    }

    fn call_target_interned(
        id: u64,
        site_id: u64,
        caller: u64,
        target_func: Option<u64>,
        status: CallTargetStatus,
    ) -> CallTargetFact {
        CallTargetFact {
            id: CallTargetId(id),
            site: CallSiteId(site_id),
            caller: FunctionId::from_raw(caller),
            target_function: target_func.map(FunctionId::from_raw),
            target_symbol: None,
            synthetic_target: None,
            edge_kind: CallEdgeKind::Direct,
            algorithm: CallAlgorithm::DirectReference,
            status,
            reason: None,
            provenance: CallProvenance::Native,
            precision: CallPrecision::Exact,
            stable_key: stable_key_for_test("scc_test_target"),
        }
    }

    /// Independent textbook recursive Tarjan SCC + Bellman-Ford fixpoint rank
    /// reference oracle over raw call edges (retaining duplicates and self-edges).
    fn reference_scc_schedule(db: &impl AnalysisHost) -> (SccSchedule, Vec<usize>) {
        let interner = db.stable_key_interner();
        let mut function_stable_keys: BTreeMap<FunctionId, StableKeyId> = BTreeMap::new();
        for fact in db.summary_store().all_summaries() {
            function_stable_keys
                .entry(fact.function)
                .or_insert(fact.callable_stable_key);
        }

        if function_stable_keys.is_empty() {
            return (
                SccSchedule {
                    sccs: Vec::new(),
                    total_functions: 0,
                    total_sccs: 0,
                    recursive_scc_count: 0,
                    max_scc_size: 0,
                },
                Vec::new(),
            );
        }

        let functions: Vec<FunctionId> = function_stable_keys.keys().copied().collect();
        let node_map: BTreeMap<FunctionId, usize> = functions
            .iter()
            .enumerate()
            .map(|(idx, &func)| (func, idx))
            .collect();
        let node_count = functions.len();

        let mut raw_adj: Vec<Vec<usize>> = vec![Vec::new(); node_count];
        let mut raw_edges: Vec<(usize, usize)> = Vec::new();
        let mut has_self_edge = vec![false; node_count];

        let call_store = db.calls_store();
        for &caller_id in &functions {
            let caller_idx = node_map[&caller_id];
            for target in call_store.outgoing_by_function(caller_id) {
                if target.status != CallTargetStatus::Resolved {
                    continue;
                }
                if let Some(callee_id) = target.target_function
                    && let Some(&callee_idx) = node_map.get(&callee_id)
                {
                    raw_adj[caller_idx].push(callee_idx);
                    raw_edges.push((caller_idx, callee_idx));
                    if caller_idx == callee_idx {
                        has_self_edge[caller_idx] = true;
                    }
                }
            }
        }

        struct RecState<'a> {
            adj: &'a [Vec<usize>],
            next_index: usize,
            disc: Vec<Option<usize>>,
            low: Vec<usize>,
            on_stack: Vec<bool>,
            stack: Vec<usize>,
            sccs: Vec<Vec<usize>>,
        }

        fn strongconnect(v: usize, st: &mut RecState<'_>) {
            let idx = st.next_index;
            st.next_index += 1;
            st.disc[v] = Some(idx);
            st.low[v] = idx;
            st.stack.push(v);
            st.on_stack[v] = true;

            for &w in &st.adj[v] {
                if st.disc[w].is_none() {
                    strongconnect(w, st);
                    st.low[v] = st.low[v].min(st.low[w]);
                } else if st.on_stack[w] {
                    st.low[v] = st.low[v].min(st.disc[w].expect("visited node has disc"));
                }
            }

            if st.low[v] == st.disc[v].expect("visited node has disc") {
                let mut component = Vec::new();
                while let Some(member) = st.stack.pop() {
                    st.on_stack[member] = false;
                    component.push(member);
                    if member == v {
                        break;
                    }
                }
                st.sccs.push(component);
            }
        }

        let mut st = RecState {
            adj: &raw_adj,
            next_index: 0,
            disc: vec![None; node_count],
            low: vec![0; node_count],
            on_stack: vec![false; node_count],
            stack: Vec::new(),
            sccs: Vec::new(),
        };
        for start in 0..node_count {
            if st.disc[start].is_none() {
                strongconnect(start, &mut st);
            }
        }

        let mut sccs = Vec::with_capacity(st.sccs.len());
        let mut scc_of_node = vec![0_usize; node_count];
        let mut total_functions = 0_usize;
        let mut recursive_scc_count = 0_usize;
        let mut max_scc_size = 0_usize;

        for (scc_idx, raw_scc) in st.sccs.iter().enumerate() {
            for &node in raw_scc {
                scc_of_node[node] = scc_idx;
            }
            let mut members_with_keys: Vec<(String, StableKeyId, FunctionId)> = raw_scc
                .iter()
                .map(|&node| {
                    let func_id = functions[node];
                    let key_id = function_stable_keys[&func_id];
                    (interner.resolve(key_id).to_string(), key_id, func_id)
                })
                .collect();
            members_with_keys.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

            let member_stable_keys: Vec<StableKeyId> =
                members_with_keys.iter().map(|(_, key, _)| *key).collect();
            let members: Vec<FunctionId> = members_with_keys.iter().map(|(_, _, id)| *id).collect();
            let size = members.len();
            let is_recursive = size > 1 || (size == 1 && has_self_edge[raw_scc[0]]);
            if is_recursive {
                recursive_scc_count += 1;
            }
            total_functions += size;
            max_scc_size = max_scc_size.max(size);

            sccs.push(Scc {
                members,
                member_stable_keys,
                is_recursive,
                size,
            });
        }

        // Fixpoint Bellman-Ford longest-path rank computation matching the
        // original reference specification.
        let mut ranks = vec![0_usize; sccs.len()];
        let mut changed = true;
        while changed {
            changed = false;
            for &(caller, callee) in &raw_edges {
                let caller_scc = scc_of_node[caller];
                let callee_scc = scc_of_node[callee];
                if caller_scc == callee_scc {
                    continue;
                }
                let required = ranks[callee_scc] + 1;
                if ranks[caller_scc] < required {
                    ranks[caller_scc] = required;
                    changed = true;
                }
            }
        }

        let mut ordered: Vec<(usize, Vec<String>, Scc)> = sccs
            .into_iter()
            .enumerate()
            .map(|(index, scc)| {
                (
                    ranks[index],
                    resolved_member_keys(&interner, &scc.member_stable_keys),
                    scc,
                )
            })
            .collect();
        ordered.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.members.cmp(&right.2.members))
        });

        let sorted_ranks: Vec<usize> = ordered.iter().map(|(rank, _, _)| *rank).collect();
        let sorted_sccs: Vec<Scc> = ordered.into_iter().map(|(_, _, scc)| scc).collect();

        (
            SccSchedule {
                total_sccs: sorted_sccs.len(),
                sccs: sorted_sccs,
                total_functions,
                recursive_scc_count,
                max_scc_size,
            },
            sorted_ranks,
        )
    }

    fn assert_matches_reference(db: &impl AnalysisHost, label: &str) -> SccSchedule {
        let actual = compute_scc_schedule(db);
        let (expected, _expected_ranks) = reference_scc_schedule(db);
        assert_eq!(actual, expected, "schedule mismatch for {label}");

        let interner = db.stable_key_interner();
        let actual_json =
            serde_json::to_string(&actual.debug_info(&interner)).expect("actual debug JSON");
        let expected_json =
            serde_json::to_string(&expected.debug_info(&interner)).expect("expected debug JSON");
        assert_eq!(
            actual_json, expected_json,
            "debug JSON mismatch for {label}"
        );

        actual
    }

    #[test]
    fn single_function_without_edges_produces_non_recursive_scc() {
        let db = build_db(vec![summary_fact(42, "func::solo")], Vec::new(), Vec::new());
        let schedule = assert_matches_reference(&db, "single_function");

        assert_eq!(schedule.total_sccs, 1);
        assert_eq!(schedule.total_functions, 1);
        assert_eq!(schedule.recursive_scc_count, 0);
        assert_eq!(schedule.max_scc_size, 1);
        assert!(!schedule.sccs[0].is_recursive);
        assert_eq!(schedule.sccs[0].members, vec![FunctionId::from_raw(42)]);
    }

    #[test]
    fn duplicate_edges_and_duplicate_self_loops_preserve_schedule() {
        let summaries = vec![
            summary_fact(1, "func::a"),
            summary_fact(2, "func::b"),
            summary_fact(3, "func::c"),
        ];
        let sites = vec![
            call_site_interned(1, 1),
            call_site_interned(2, 1),
            call_site_interned(3, 2),
            call_site_interned(4, 3),
        ];
        let targets = vec![
            // Duplicate edges A -> B
            call_target_interned(1, 1, 1, Some(2), CallTargetStatus::Resolved),
            call_target_interned(2, 1, 1, Some(2), CallTargetStatus::Resolved),
            call_target_interned(3, 2, 1, Some(2), CallTargetStatus::Resolved),
            // Duplicate self-loops on B
            call_target_interned(4, 3, 2, Some(2), CallTargetStatus::Resolved),
            call_target_interned(5, 3, 2, Some(2), CallTargetStatus::Resolved),
            // Duplicate edges B -> C
            call_target_interned(6, 3, 2, Some(3), CallTargetStatus::Resolved),
            call_target_interned(7, 3, 2, Some(3), CallTargetStatus::Resolved),
            // Duplicate self-loops on C
            call_target_interned(8, 4, 3, Some(3), CallTargetStatus::Resolved),
            call_target_interned(9, 4, 3, Some(3), CallTargetStatus::Resolved),
        ];

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = assert_matches_reference(&db, "duplicate_edges_and_self_loops");

        assert_eq!(schedule.total_sccs, 3);
        assert_eq!(schedule.recursive_scc_count, 2);
        assert_eq!(member_texts(&interner, &schedule.sccs[0]), vec!["func::c"]);
        assert!(schedule.sccs[0].is_recursive);
        assert_eq!(member_texts(&interner, &schedule.sccs[1]), vec!["func::b"]);
        assert!(schedule.sccs[1].is_recursive);
        assert_eq!(member_texts(&interner, &schedule.sccs[2]), vec!["func::a"]);
        assert!(!schedule.sccs[2].is_recursive);
    }

    #[test]
    fn self_loop_edges_with_callers_and_callees_classify_correctly() {
        // A -> B, B -> B, B -> C, D -> D (D independent leaf; C and D both rank 0)
        let summaries = vec![
            summary_fact(1, "func::a"),
            summary_fact(2, "func::b"),
            summary_fact(3, "func::c"),
            summary_fact(4, "func::d"),
        ];
        let sites = vec![
            call_site_interned(1, 1),
            call_site_interned(2, 2),
            call_site_interned(3, 4),
        ];
        let targets = vec![
            call_target_interned(1, 1, 1, Some(2), CallTargetStatus::Resolved),
            call_target_interned(2, 2, 2, Some(2), CallTargetStatus::Resolved),
            call_target_interned(3, 2, 2, Some(3), CallTargetStatus::Resolved),
            call_target_interned(4, 3, 4, Some(4), CallTargetStatus::Resolved),
        ];

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = assert_matches_reference(&db, "self_loop_callers_and_callees");

        let order: Vec<Vec<String>> = schedule
            .sccs
            .iter()
            .map(|scc| member_texts(&interner, scc))
            .collect();
        let flags: Vec<bool> = schedule.sccs.iter().map(|scc| scc.is_recursive).collect();
        assert_eq!(
            order,
            vec![
                vec!["func::c"],
                vec!["func::d"],
                vec!["func::b"],
                vec!["func::a"],
            ]
        );
        assert_eq!(flags, vec![false, true, true, false]);
    }

    #[test]
    fn asymmetric_diamond_uses_longest_path_rank_and_stable_key_tie_breaks() {
        // Asymmetric diamond:
        //   A -> B -> D
        //   A -> C -> E -> D
        // Ranks: D=0, B=1, E=1, C=2, A=3.
        // At rank 1, B ("func::zeta") vs E ("func::alpha") must order E before B.
        let summaries = vec![
            summary_fact(1, "func::root_a"),
            summary_fact(2, "func::zeta_b"),
            summary_fact(3, "func::mid_c"),
            summary_fact(4, "func::leaf_d"),
            summary_fact(5, "func::alpha_e"),
        ];
        let sites = vec![
            call_site_interned(1, 1),
            call_site_interned(2, 2),
            call_site_interned(3, 3),
            call_site_interned(4, 5),
        ];
        let targets = vec![
            call_target_interned(1, 1, 1, Some(2), CallTargetStatus::Resolved),
            call_target_interned(2, 1, 1, Some(3), CallTargetStatus::Resolved),
            call_target_interned(3, 2, 2, Some(4), CallTargetStatus::Resolved),
            call_target_interned(4, 3, 3, Some(5), CallTargetStatus::Resolved),
            call_target_interned(5, 4, 5, Some(4), CallTargetStatus::Resolved),
        ];

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = assert_matches_reference(&db, "asymmetric_diamond");

        let order: Vec<Vec<String>> = schedule
            .sccs
            .iter()
            .map(|scc| member_texts(&interner, scc))
            .collect();
        assert_eq!(
            order,
            vec![
                vec!["func::leaf_d"],
                vec!["func::alpha_e"],
                vec!["func::zeta_b"],
                vec!["func::mid_c"],
                vec!["func::root_a"],
            ]
        );
    }

    #[test]
    fn complex_multi_scc_dag_nested_cycles_and_disconnected_subgraphs_match_reference() {
        // Subgraph 1: Figure-8 cycle {1, 2, 3} -> 2-cycle {4, 5} -> leaf 6
        // Subgraph 2: Complete 3-clique {7, 8, 9} (rank 0, ties with leaf 6 by key)
        // Subgraph 3: Disconnected singleton 10 + self-loop 11
        let summaries = vec![
            summary_fact(1, "g1::c"),
            summary_fact(2, "g1::a"),
            summary_fact(3, "g1::b"),
            summary_fact(4, "g1::e"),
            summary_fact(5, "g1::d"),
            summary_fact(6, "g1::leaf"),
            summary_fact(7, "g2::z"),
            summary_fact(8, "g2::m"),
            summary_fact(9, "g2::a"),
            summary_fact(10, "g3::iso"),
            summary_fact(11, "g3::self"),
        ];
        let mut sites = Vec::new();
        for id in 1..=11_u64 {
            sites.push(call_site_interned(id, id));
        }
        let edges: &[(u64, u64)] = &[
            // Figure-8: 1 -> 2 -> 1 and 2 -> 3 -> 2, plus chord 1 -> 3
            (1, 2),
            (2, 1),
            (2, 3),
            (3, 2),
            (1, 3),
            // Cross-SCC from figure-8 to 2-cycle and shortcut directly to leaf
            (3, 4),
            (1, 6),
            // 2-cycle: 4 <-> 5, with self-loop on 4, calling leaf 6
            (4, 5),
            (5, 4),
            (4, 4),
            (5, 6),
            // Complete 3-clique {7, 8, 9}
            (7, 8),
            (7, 9),
            (8, 7),
            (8, 9),
            (9, 7),
            (9, 8),
            // Self-loop on 11
            (11, 11),
        ];
        let targets: Vec<CallTargetFact> = edges
            .iter()
            .enumerate()
            .map(|(i, &(caller, callee))| {
                call_target_interned(
                    (i + 1) as u64,
                    caller,
                    caller,
                    Some(callee),
                    CallTargetStatus::Resolved,
                )
            })
            .collect();

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = assert_matches_reference(&db, "complex_multi_scc_dag");

        assert_eq!(schedule.total_functions, 11);
        assert_eq!(schedule.total_sccs, 6);
        assert_eq!(schedule.recursive_scc_count, 4);
        assert_eq!(schedule.max_scc_size, 3);

        // Rank 0: leaf 6 ("g1::leaf"), 3-clique ("g2::a", "g2::m", "g2::z"),
        //         iso 10 ("g3::iso"), self 11 ("g3::self").
        // Rank 1: 2-cycle ("g1::d", "g1::e").
        // Rank 2: figure-8 ("g1::a", "g1::b", "g1::c").
        let order: Vec<Vec<String>> = schedule
            .sccs
            .iter()
            .map(|scc| member_texts(&interner, scc))
            .collect();
        assert_eq!(
            order,
            vec![
                vec!["g1::leaf"],
                vec!["g2::a", "g2::m", "g2::z"],
                vec!["g3::iso"],
                vec!["g3::self"],
                vec!["g1::d", "g1::e"],
                vec!["g1::a", "g1::b", "g1::c"],
            ]
        );
    }

    #[test]
    fn unresolved_none_out_of_set_and_duplicate_summaries_match_reference() {
        // Function 1 has two summaries; first callable_stable_key must win.
        let mut second_summary_for_1 = summary_fact(1, "func::ignored_second_key");
        second_summary_for_1.domain = SummaryDomainKind::DataFlowTito;
        second_summary_for_1.stable_key = stable_key_for_test("summary:dataflow:func::a");

        let summaries = vec![
            summary_fact(1, "func::a"),
            second_summary_for_1,
            summary_fact(2, "func::b"),
        ];
        // Caller 99 is NOT in the summary set; callee 100 is NOT in the summary set.
        let sites = vec![
            call_site_interned(1, 1),
            call_site_interned(2, 2),
            call_site_interned(3, 99),
        ];
        let targets = vec![
            // Ignored: unresolved status
            call_target_interned(1, 1, 1, Some(2), CallTargetStatus::Unresolved),
            // Ignored: None target_function
            call_target_interned(2, 1, 1, None, CallTargetStatus::Resolved),
            // Ignored: callee outside summary set
            call_target_interned(3, 1, 1, Some(100), CallTargetStatus::Resolved),
            // Ignored: caller outside summary set calling in-set callee
            call_target_interned(4, 3, 99, Some(1), CallTargetStatus::Resolved),
            // Ignored: out-of-set self-loop
            call_target_interned(5, 3, 99, Some(99), CallTargetStatus::Resolved),
            // Kept: valid resolved in-set edge 2 -> 1
            call_target_interned(6, 2, 2, Some(1), CallTargetStatus::Resolved),
        ];

        let db = build_db(summaries, sites, targets);
        let interner = db.stable_key_interner();
        let schedule = assert_matches_reference(&db, "filtered_edges_and_duplicate_summaries");

        assert_eq!(schedule.total_sccs, 2);
        assert_eq!(schedule.total_functions, 2);
        assert_eq!(schedule.recursive_scc_count, 0);
        assert_eq!(member_texts(&interner, &schedule.sccs[0]), vec!["func::a"]);
        assert_eq!(member_texts(&interner, &schedule.sccs[1]), vec!["func::b"]);
    }

    #[test]
    fn schedule_is_invariant_to_summary_and_call_insertion_order() {
        let base_summaries = vec![
            summary_fact(10, "m::a"),
            summary_fact(20, "m::b"),
            summary_fact(30, "m::c"),
            summary_fact(40, "m::d"),
            summary_fact(50, "m::e"),
        ];
        let base_sites = vec![
            call_site_interned(1, 10),
            call_site_interned(2, 20),
            call_site_interned(3, 30),
            call_site_interned(4, 40),
        ];
        let base_targets = vec![
            call_target_interned(1, 1, 10, Some(20), CallTargetStatus::Resolved),
            call_target_interned(2, 2, 20, Some(30), CallTargetStatus::Resolved),
            call_target_interned(3, 3, 30, Some(20), CallTargetStatus::Resolved),
            call_target_interned(4, 2, 20, Some(40), CallTargetStatus::Resolved),
            call_target_interned(5, 4, 40, Some(50), CallTargetStatus::Resolved),
        ];

        let db_forward = build_db(
            base_summaries.clone(),
            base_sites.clone(),
            base_targets.clone(),
        );
        let sched_forward = assert_matches_reference(&db_forward, "insertion_order_forward");

        let mut rev_summaries = base_summaries;
        rev_summaries.reverse();
        let mut rev_sites = base_sites;
        rev_sites.reverse();
        let mut rev_targets = base_targets;
        rev_targets.reverse();

        let db_reverse = build_db(rev_summaries, rev_sites, rev_targets);
        let sched_reverse = assert_matches_reference(&db_reverse, "insertion_order_reverse");

        assert_eq!(sched_forward, sched_reverse);
    }

    #[test]
    fn deep_chain_of_25000_nodes_is_stack_safe_and_preserves_callee_first_order() {
        // Run on a deliberately small 1 MiB thread stack so any recursive DFS
        // over 25,000 frames would immediately overflow the stack.
        let handle = std::thread::Builder::new()
            .name("scc-deep-chain-25k".to_string())
            .stack_size(1024 * 1024)
            .spawn(|| {
                const N: usize = 25_000;
                let mut summaries = Vec::with_capacity(N);
                let mut sites = Vec::with_capacity(N - 1);
                let mut targets = Vec::with_capacity(N - 1);

                for i in 0..N {
                    let id = (i + 1) as u64;
                    summaries.push(summary_fact(id, &format!("chain::{i:05}")));
                    if i + 1 < N {
                        sites.push(call_site_interned(id, id));
                        targets.push(call_target_interned(
                            id,
                            id,
                            id,
                            Some(id + 1),
                            CallTargetStatus::Resolved,
                        ));
                    }
                }

                let db = build_db(summaries, sites, targets);
                let schedule = compute_scc_schedule(&db);

                assert_eq!(schedule.total_functions, N);
                assert_eq!(schedule.total_sccs, N);
                assert_eq!(schedule.recursive_scc_count, 0);
                assert_eq!(schedule.max_scc_size, 1);

                // Callee-first order: node N (rank 0) first, down to node 1 (rank N-1) last.
                for (pos, scc) in schedule.sccs.iter().enumerate() {
                    let expected_id = FunctionId::from_raw((N - pos) as u64);
                    assert_eq!(scc.size, 1);
                    assert!(!scc.is_recursive);
                    assert_eq!(scc.members, vec![expected_id]);
                }
            })
            .expect("spawn stack-safety thread");
        handle.join().expect("deep chain thread should not panic");
    }

    #[test]
    fn deep_cycle_of_25000_nodes_is_stack_safe_and_forms_single_recursive_scc() {
        let handle = std::thread::Builder::new()
            .name("scc-deep-cycle-25k".to_string())
            .stack_size(1024 * 1024)
            .spawn(|| {
                const N: usize = 25_000;
                let mut summaries = Vec::with_capacity(N);
                let mut sites = Vec::with_capacity(N);
                let mut targets = Vec::with_capacity(N);

                for i in 0..N {
                    let id = (i + 1) as u64;
                    let next_id = if i + 1 < N { id + 1 } else { 1 };
                    // Assign reverse-sorted key texts to verify member sorting too.
                    summaries.push(summary_fact(id, &format!("cycle::{:05}", N - 1 - i)));
                    sites.push(call_site_interned(id, id));
                    targets.push(call_target_interned(
                        id,
                        id,
                        id,
                        Some(next_id),
                        CallTargetStatus::Resolved,
                    ));
                }

                let db = build_db(summaries, sites, targets);
                let schedule = compute_scc_schedule(&db);

                assert_eq!(schedule.total_functions, N);
                assert_eq!(schedule.total_sccs, 1);
                assert_eq!(schedule.recursive_scc_count, 1);
                assert_eq!(schedule.max_scc_size, N);

                let scc = &schedule.sccs[0];
                assert!(scc.is_recursive);
                assert_eq!(scc.size, N);
                // Because key texts were reversed relative to FunctionIds, sorted
                // members run from FunctionId(N) down to FunctionId(1).
                for (pos, &member) in scc.members.iter().enumerate() {
                    assert_eq!(member, FunctionId::from_raw((N - pos) as u64));
                }
            })
            .expect("spawn stack-safety thread");
        handle.join().expect("deep cycle thread should not panic");
    }

    #[test]
    fn randomized_graphs_match_reference_tarjan_and_fixpoint_ranks() {
        struct SplitMix64(u64);

        impl SplitMix64 {
            fn next_u64(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^ (z >> 31)
            }

            fn gen_range(&mut self, upper: usize) -> usize {
                (self.next_u64() as usize) % upper
            }
        }

        let mut rng = SplitMix64(0x5EED_CAFE_BABE_1234);

        for case_idx in 0..160_usize {
            let node_count = 1 + rng.gen_range(36);
            // Non-contiguous FunctionIds and permuted stable keys.
            let mut func_ids: Vec<u64> = (0..node_count)
                .map(|i| (i as u64) * 13 + 7 + (case_idx as u64) * 3)
                .collect();
            for i in (1..node_count).rev() {
                let j = rng.gen_range(i + 1);
                func_ids.swap(i, j);
            }

            let mut key_order: Vec<usize> = (0..node_count).collect();
            for i in (1..node_count).rev() {
                let j = rng.gen_range(i + 1);
                key_order.swap(i, j);
            }

            let summaries: Vec<_> = (0..node_count)
                .map(|i| {
                    let key = format!("rand_{case_idx:03}::fn_{:03}", key_order[i]);
                    summary_fact(func_ids[i], &key)
                })
                .collect();

            // Include two out-of-set function IDs to exercise target filtering.
            let out_of_set_caller = 900_001_u64;
            let out_of_set_callee = 900_002_u64;

            let mut sites = Vec::with_capacity(node_count + 1);
            for (idx, &func_id) in func_ids.iter().enumerate() {
                sites.push(call_site_interned((idx + 1) as u64, func_id));
            }
            let extra_site_id = (node_count + 1) as u64;
            sites.push(call_site_interned(extra_site_id, out_of_set_caller));

            // Vary edge density across cases: sparse, medium, dense, and duplicate-heavy.
            let edge_count = match case_idx % 4 {
                0 => rng.gen_range(node_count + 1),
                1 => node_count + rng.gen_range(node_count * 2 + 1),
                2 => node_count * 2 + rng.gen_range(node_count * 3 + 1),
                _ => rng.gen_range(node_count * 4 + 1),
            };

            let mut targets = Vec::with_capacity(edge_count + 4);
            for edge_idx in 0..edge_count {
                let roll = rng.gen_range(20);
                let (site_id, caller, callee, status) = if roll == 0 {
                    // Out-of-set caller
                    (
                        extra_site_id,
                        out_of_set_caller,
                        Some(func_ids[rng.gen_range(node_count)]),
                        CallTargetStatus::Resolved,
                    )
                } else if roll == 1 {
                    // Out-of-set callee
                    let c_idx = rng.gen_range(node_count);
                    (
                        (c_idx + 1) as u64,
                        func_ids[c_idx],
                        Some(out_of_set_callee),
                        CallTargetStatus::Resolved,
                    )
                } else if roll == 2 {
                    // Unresolved edge
                    let c_idx = rng.gen_range(node_count);
                    let t_idx = rng.gen_range(node_count);
                    (
                        (c_idx + 1) as u64,
                        func_ids[c_idx],
                        Some(func_ids[t_idx]),
                        CallTargetStatus::Unresolved,
                    )
                } else if roll == 3 {
                    // None target_function
                    let c_idx = rng.gen_range(node_count);
                    (
                        (c_idx + 1) as u64,
                        func_ids[c_idx],
                        None,
                        CallTargetStatus::Resolved,
                    )
                } else {
                    // Resolved in-set edge (naturally includes self-loops and duplicates)
                    let c_idx = rng.gen_range(node_count);
                    let t_idx = rng.gen_range(node_count);
                    (
                        (c_idx + 1) as u64,
                        func_ids[c_idx],
                        Some(func_ids[t_idx]),
                        CallTargetStatus::Resolved,
                    )
                };

                targets.push(call_target_interned(
                    (edge_idx + 1) as u64,
                    site_id,
                    caller,
                    callee,
                    status,
                ));
            }

            let db = build_db(summaries, sites, targets);
            let actual = assert_matches_reference(&db, &format!("random_case_{case_idx}"));

            // Also verify rank parity directly via internal helpers against reference ranks.
            let (_expected, expected_ranks) = reference_scc_schedule(&db);
            let functions_sorted: Vec<FunctionId> = {
                let mut ids = func_ids
                    .iter()
                    .copied()
                    .map(FunctionId::from_raw)
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                ids
            };
            let mut raw_edges = Vec::new();
            for target in db.calls_store().targets() {
                if target.status != CallTargetStatus::Resolved {
                    continue;
                }
                if let Some(callee) = target.target_function
                    && let Ok(c_idx) = functions_sorted.binary_search(&target.caller)
                    && let Ok(t_idx) = functions_sorted.binary_search(&callee)
                {
                    raw_edges.push(pack_edge(c_idx as u32, t_idx as u32));
                }
            }
            let compact = CompactCallGraph::from_packed_edges(functions_sorted.len(), raw_edges);
            let tarjan = tarjan_scc_iterative(&compact);
            let actual_ranks = compute_scc_ranks(&compact, &tarjan);
            let functions_slice = functions_sorted.as_slice();
            let rank_by_func: BTreeMap<FunctionId, usize> = tarjan
                .sccs
                .iter()
                .enumerate()
                .flat_map(|(scc_idx, members)| {
                    let rank = actual_ranks[scc_idx];
                    members
                        .iter()
                        .map(move |&node| (functions_slice[node as usize], rank))
                })
                .collect();
            let actual_ranks_in_schedule_order: Vec<usize> = actual
                .sccs
                .iter()
                .map(|scc| rank_by_func[&scc.members[0]])
                .collect();
            assert_eq!(actual_ranks_in_schedule_order, expected_ranks);
            assert_eq!(actual.total_functions, node_count);
        }
    }
}
