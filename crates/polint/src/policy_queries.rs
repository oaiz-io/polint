use crate::analysis::aliases::facts::{AliasOperand, AliasStatus};
use crate::analysis::calls::facts::{
    CallAlgorithm, CallCallee, CallPrecision, CallSiteFact, CallTargetStatus,
};
use crate::analysis::cfg::facts::{BasicBlockKind, CfgEdgeKind, CfgView};
use crate::analysis::cfg::ids::BasicBlockId;
use crate::analysis::data_flow::facts::{
    DataFlowConfidence, DataFlowEdgeFact, DataFlowEdgeKind, DataFlowNodeFact, DataFlowNodeKind,
    DataFlowPrecision,
};
use crate::analysis::data_flow::store::DataFlowStore;
use crate::analysis::ids::{CallSiteId, DataFlowNodeId, MirBodyId, MirOpId, PlaceId};
use crate::analysis::ifds::{
    DataFlowPath, DataFlowPathStatus, DataFlowSearchBudget, find_taint_paths,
};
use crate::analysis::mir::op::{
    AssignMode, BranchNilTest, ConservativeAction, MirOperation, MirOperationKind, MirValue,
};
use crate::analysis::places::{PlaceFact, PlaceProjection, PlaceRoot};
use crate::analysis::reachability::facts::{ReachabilityRootFact, RootKind};
use crate::analysis::refined_calls::facts::{RefinedCallConfidence, RefinedCallEdgeFact};
use crate::core::{AnalysisDb, FileId, FunctionFact, FunctionId};
use crate::sdk::policy::{
    ArgumentBinding, BarrierPattern, BarrierPatternKind, EventPattern, EventPatternKind, FlowQuery,
    GuardPattern, GuardPatternKind, GuardQuery, LifecycleQuery, PolicyConfidence,
    PolicyEvidenceEdgeKind, PolicyOperation, PolicyOutcome, PolicyPrecision, PolicyResult,
    PolicyStatus, PolicyViolation, ReachQuery, SinkPattern, SinkPatternKind, SourcePattern,
    SourcePatternKind,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

fn observe_events(count: usize) {
    crate::core::rule::observe_events(count as u64);
}

/// Resets the per-rule observation counter and returns what it held.
pub(crate) fn take_observed_events() -> u64 {
    crate::core::rule::take_observed_events()
}

/// Counts observations on this thread as a policy query does, so rule
/// dispatch tests can check each count stays with the rule that made it.
#[cfg(test)]
pub(crate) fn observe_events_for_test(count: usize) {
    observe_events(count);
}

pub(crate) fn matching_events(db: &AnalysisDb, query: EventPattern) -> Vec<PolicyViolation> {
    let query_digest = query.query_digest();
    let results = normalize_policy_results(match query.kind() {
        EventPatternKind::Call => matching_call_events(db, &query, &query_digest),
        EventPatternKind::WriteField => Vec::new(),
    });
    observe_events(results.len());
    results
}

pub(crate) fn forbidden_reachable(db: &AnalysisDb, query: ReachQuery) -> Vec<PolicyViolation> {
    let query_digest = query.query_digest();
    let results = normalize_policy_results(forbidden_reachable_calls(db, &query, &query_digest));
    observe_events(results.len());
    results
}

pub(crate) fn missing_guards(db: &AnalysisDb, query: GuardQuery) -> Vec<PolicyViolation> {
    let query_digest = query.query_digest();
    normalize_policy_results(missing_guard_calls(db, &query, &query_digest))
}

pub(crate) fn guard_outcomes(db: &AnalysisDb, query: GuardQuery) -> Vec<PolicyResult> {
    let query_digest = query.outcome_query_digest();
    normalize_policy_outcomes(guard_outcome_results(db, &query, &query_digest))
}

pub(crate) fn missing_cleanup(db: &AnalysisDb, query: LifecycleQuery) -> Vec<PolicyViolation> {
    let query_digest = query.query_digest();
    normalize_policy_results(missing_cleanup_calls(db, &query, &query_digest))
}

pub(crate) fn forbidden_flows(db: &AnalysisDb, query: FlowQuery) -> Vec<PolicyViolation> {
    let query_digest = query.query_digest();
    let results = normalize_policy_results(forbidden_data_flows(db, &query, &query_digest));
    observe_events(results.len());
    results
}

fn normalize_policy_results(mut results: Vec<PolicyViolation>) -> Vec<PolicyViolation> {
    results.sort_by_key(PolicyViolation::stable_key);
    results.dedup_by(|left, right| left.stable_key() == right.stable_key());
    results
}

fn normalize_policy_outcomes(mut results: Vec<PolicyResult>) -> Vec<PolicyResult> {
    results.sort_by_key(PolicyResult::stable_key);
    results.dedup_by(|left, right| left.stable_key() == right.stable_key());
    results
}

fn forbidden_data_flows(
    db: &AnalysisDb,
    query: &FlowQuery,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    if query.max_depth == 0 || query.max_paths == 0 {
        return Vec::new();
    }

    // With the Go program's flow bodies loaded, the taint solver answers for Go
    // and the value-flow graph for every other language.
    let mut results = if db.go_flow_program().is_some() {
        go_forbidden_data_flows(db, query, query_digest)
    } else {
        Vec::new()
    };
    let go_answered = db.go_flow_program().is_some();
    let other_results = graph_forbidden_data_flows(db, query, query_digest)
        .into_iter()
        .filter(|violation| !(go_answered && is_go_file(db, violation.file())));
    for violation in other_results {
        if results.len() >= query.max_paths {
            break;
        }
        results.push(violation);
    }
    results
}

fn is_go_file(db: &AnalysisDb, path: &str) -> bool {
    db.files()
        .iter()
        .find(|file| file.relative_path == path)
        .map_or(path.ends_with(".go"), |file| {
            file.language == crate::core::Language::Go
        })
}

/// The forbidden flows the taint solver finds in the Go program, one per sink
/// reached, most precise first up to the query's path limit.
fn go_forbidden_data_flows(
    db: &AnalysisDb,
    query: &FlowQuery,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    let mut spec = crate::sdk::facts::FlowSpec::new();
    spec = match query.source.kind() {
        SourcePatternKind::HttpRequest => {
            spec.source(crate::sdk::facts::FlowSource::model("http_request"))
        }
        SourcePatternKind::SecretLike => spec.source(crate::sdk::facts::FlowSource::named(
            query.source.values().iter().cloned(),
        )),
    };
    for target in query.sink.values() {
        spec = match (query.sink.kind(), query.sink.argument_position()) {
            (SinkPatternKind::Call, Some(position)) => {
                spec.sink(crate::sdk::facts::FlowSink::call_argument(target, position))
            }
            (SinkPatternKind::Call, None) => spec.sink(crate::sdk::facts::FlowSink::call(target)),
            (SinkPatternKind::Logger, _) => spec,
        };
    }
    if query.sink.kind() == SinkPatternKind::Logger {
        spec = spec.sink(crate::sdk::facts::FlowSink::model("log"));
    }
    if query.barriers.kind() == BarrierPatternKind::CallAny {
        for barrier in query.barriers.values() {
            spec = spec.sanitizer(barrier);
        }
    }
    let answer = crate::flow_queries::go_flows(db, &spec);
    let mut results = Vec::new();
    for flow in &answer.flows {
        let precision = match flow.precision {
            crate::sdk::facts::FlowPrecision::Exact => PolicyPrecision::Exact,
            crate::sdk::facts::FlowPrecision::SetupAware => PolicyPrecision::SetupAware,
            crate::sdk::facts::FlowPrecision::Conservative => PolicyPrecision::Conservative,
            crate::sdk::facts::FlowPrecision::Heuristic => PolicyPrecision::Heuristic,
        };
        let status = if matches!(
            precision,
            PolicyPrecision::Exact | PolicyPrecision::SetupAware
        ) {
            PolicyStatus::Exact
        } else {
            PolicyStatus::Heuristic
        };
        let barrier_status = match query.barriers.kind() {
            BarrierPatternKind::None => "not_configured",
            BarrierPatternKind::CallAny => "uncovered",
        };
        let mut evidence = vec![
            ("policy".to_string(), "forbidden_flow".to_string()),
            (
                "source".to_string(),
                format!(
                    "{}:{}:{}",
                    flow.source.path, flow.source.line, flow.source.column
                ),
            ),
            ("sink".to_string(), flow.sink.function.clone()),
            ("path_status".to_string(), "found".to_string()),
            ("path_step_count".to_string(), flow.steps.len().to_string()),
            ("barrier_status".to_string(), barrier_status.to_string()),
            (
                "supported_scope".to_string(),
                "go_interprocedural_taint".to_string(),
            ),
            (
                "minimum_precision".to_string(),
                policy_precision_label(query.minimum_precision).to_string(),
            ),
        ];
        if !flow.unknowns.is_empty() {
            evidence.push(("flow_unknowns".to_string(), flow.unknowns.len().to_string()));
        }
        let violation = PolicyViolation::new(
            PolicyOperation::DataFlowForbidden,
            query_digest,
            flow.sink.path.clone(),
            crate::diagnostics::TextRange::point(flow.sink.line.max(1), flow.sink.column.max(1)),
            status,
            precision,
            evidence,
        )
        .with_structured_evidence(crate::sdk::dataflow::flow_evidence(flow));
        if data_flow_violation_meets_minimum(&violation, query.minimum_precision) {
            results.push(violation);
        }
    }
    results.sort_by_key(|violation| std::cmp::Reverse(precision_rank(violation.precision())));
    results.truncate(query.max_paths);
    results
}

fn graph_forbidden_data_flows(
    db: &AnalysisDb,
    query: &FlowQuery,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    let Some(store) = db.data_flow_store() else {
        return Vec::new();
    };

    let site_by_id = call_sites_by_id(db);
    let sanitizer_sites = matching_sanitizer_sites(db, &site_by_id, &query.barriers);
    let sources = matching_flow_sources(db, store, &query.source);
    let sinks = matching_flow_sinks(db, store, &query.sink, &site_by_id);
    if sources.is_empty() || sinks.is_empty() {
        return Vec::new();
    }

    let budget = DataFlowSearchBudget {
        max_depth: query.max_depth,
        max_paths: query.max_paths,
    };
    let mut results: Vec<PolicyViolation> = Vec::new();
    let mut emitted = BTreeSet::new();

    'sources: for source in &sources {
        for sink in &sinks {
            let paths =
                find_taint_paths(db, store, source.node, sink.node, &sanitizer_sites, budget);
            for path in paths {
                match path.status {
                    DataFlowPathStatus::Found => {
                        let key = flow_result_key(source, sink, &path);
                        if emitted.insert(key) {
                            let violation =
                                flow_violation(db, store, source, sink, &path, query, query_digest);
                            if !data_flow_violation_meets_minimum(
                                &violation,
                                query.minimum_precision,
                            ) {
                                continue;
                            }
                            if !push_capped_data_flow_violation(
                                &mut results,
                                violation,
                                query.max_paths,
                            ) {
                                break 'sources;
                            }
                        }
                    }
                    DataFlowPathStatus::Unknown | DataFlowPathStatus::BudgetExceeded => {
                        let key = flow_result_key(source, sink, &path);
                        if emitted.insert(key) {
                            let violation =
                                flow_violation(db, store, source, sink, &path, query, query_digest);
                            if !data_flow_violation_meets_minimum(
                                &violation,
                                query.minimum_precision,
                            ) {
                                continue;
                            }
                            if !push_capped_data_flow_violation(
                                &mut results,
                                violation,
                                query.max_paths,
                            ) {
                                break 'sources;
                            }
                        }
                    }
                    DataFlowPathStatus::NotFound => {}
                }
            }
        }
    }

    results
}

fn matching_call_events(
    db: &AnalysisDb,
    pattern: &EventPattern,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    let site_by_id = call_sites_by_id(db);
    db.refined_call_edges()
        .iter()
        .filter_map(|edge| {
            if call_pattern_matches_edge(db, pattern, edge, &site_by_id) {
                Some(violation_for_edge(
                    db,
                    edge,
                    &site_by_id,
                    PolicyOperation::EventsMatching,
                    query_digest,
                    policy_precision_from_call_precision(edge.precision),
                    vec![
                        ("event", "call".to_string()),
                        ("target", best_call_target_label(db, edge, &site_by_id)),
                    ],
                ))
            } else {
                None
            }
        })
        .chain(matching_function_call_events(db, pattern, query_digest))
        .collect()
}

fn matching_function_call_events(
    db: &AnalysisDb,
    pattern: &EventPattern,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    if !db.call_sites().is_empty() {
        return Vec::new();
    }

    db.functions()
        .iter()
        .filter_map(|function| {
            let target = function_call_match(function, pattern)?;
            Some(PolicyViolation::new(
                PolicyOperation::EventsMatching,
                query_digest,
                db.path_for(function.file),
                function.span.diagnostic_range(),
                PolicyStatus::Heuristic,
                PolicyPrecision::Syntax,
                vec![
                    ("event".to_string(), "call".to_string()),
                    ("target".to_string(), target.to_string()),
                    ("function".to_string(), function.name.clone()),
                    (
                        "event_source".to_string(),
                        "syntax_function_calls".to_string(),
                    ),
                ],
            ))
        })
        .collect()
}

fn forbidden_reachable_calls(
    db: &AnalysisDb,
    query: &ReachQuery,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    if query.max_depth == 0 || query.max_paths == 0 {
        return Vec::new();
    }

    let site_by_id = call_sites_by_id(db);
    let roots = selected_reachability_roots(db, query);
    let adjacency = refined_adjacency(db, query, &site_by_id);
    let mut results = Vec::new();
    let mut emitted = BTreeSet::new();
    let mut truncated = false;

    'roots: for root in roots {
        let root_label = root_label(db, root);
        let mut queue = VecDeque::new();
        let mut visited = BTreeSet::new();
        queue.push_back(SearchState {
            function: root.target_function,
            path: Vec::new(),
        });
        visited.insert(root.target_function);

        while let Some(state) = queue.pop_front() {
            let Some(edges) = adjacency.get(&state.function) else {
                continue;
            };

            for &edge in edges {
                let edge_depth = state.path.len() + 1;
                if edge_depth > query.max_depth {
                    truncated = true;
                    continue;
                }

                if call_pattern_matches_edge(db, &query.target, edge, &site_by_id) {
                    // Only materialize labels for reported paths. An exact
                    // terminal call cannot strengthen a modeled earlier hop.
                    let mut labels = vec![root_label.clone()];
                    let mut hops = Vec::with_capacity(edge_depth);
                    let mut precision = PolicyPrecision::Exact;
                    for hop in state.path.iter().copied().chain([edge]) {
                        labels.push(best_call_target_label(db, hop, &site_by_id));
                        let level = policy_precision_from_call_precision(hop.precision);
                        hops.push((
                            policy_status_from_call_status_and_precision(hop.status, level),
                            level,
                        ));
                        precision = min_policy_precision([precision, level]);
                    }
                    let violation = violation_for_edge(
                        db,
                        edge,
                        &site_by_id,
                        PolicyOperation::CallsForbiddenReachable,
                        query_digest,
                        precision,
                        vec![
                            ("root", root_label.clone()),
                            ("path", labels.join(" -> ")),
                            ("target", best_call_target_label(db, edge, &site_by_id)),
                            ("depth", edge_depth.to_string()),
                        ],
                    );
                    // Direct and scheduled edges can yield the same diagnostic.
                    // Count its original identity before marking any result as
                    // truncated, and still traverse both roles below.
                    if emitted.insert(violation.stable_key()) {
                        if results.len() >= query.max_paths {
                            truncated = true;
                            break 'roots;
                        }
                        results.push(
                            violation
                                .with_path_evidence(labels, PolicyEvidenceEdgeKind::Call(&hops)),
                        );
                    }
                }

                if traversable(edge)
                    && let Some(target_function) = edge.target_function
                    && visited.insert(target_function)
                {
                    let mut path = state.path.clone();
                    path.push(edge);
                    queue.push_back(SearchState {
                        function: target_function,
                        path,
                    });
                }
            }
        }
    }

    if truncated && let Some(last) = results.pop() {
        results.push(last.with_budget_exceeded("reach_query_budget"));
    }

    results
}

/// A query spends one result slot per protected site. A direct
/// refutation stands, while a proof must cover every matching role.
struct ProtectedSite<'a> {
    event: &'a ControlCallEvent,
    scheduled: Option<&'a ControlCallEvent>,
}

impl<'a> ProtectedSite<'a> {
    fn matching(site: &[&'a ControlCallEvent], pattern: &EventPattern) -> Option<Self> {
        let mut matching = site
            .iter()
            .copied()
            .filter(|event| event_matches_pattern(event, pattern));
        let scheduled = matching.clone().find(|event| event.scheduled);
        // Factory copies and different targets can match the same operation.
        // Any matching forwarder prevents proof from the written arguments.
        let event = matching
            .clone()
            .find(|event| !event.scheduled && event.remapped_arguments)
            .or_else(|| matching.find(|event| !event.scheduled))
            .or(scheduled)?;
        Some(Self { event, scheduled })
    }

    fn coverage(self, coverage: RelationCoverage) -> (&'a ControlCallEvent, RelationCoverage) {
        match (coverage, self.scheduled) {
            (RelationCoverage::Established, Some(callback)) => (
                callback,
                RelationCoverage::NotEstablished(SCHEDULED_CALLBACK),
            ),
            _ => (self.event, coverage),
        }
    }
}

fn missing_guard_calls(
    db: &AnalysisDb,
    query: &GuardQuery,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    if query.max_depth == 0
        || query.max_paths == 0
        || query.event.kind() != EventPatternKind::Call
        || query.guard.kind() != GuardPatternKind::CallAny
    {
        return Vec::new();
    }

    let events = ordered_control_call_events(
        db,
        query.minimum_precision,
        ControlProof::Guard(&query.guard),
    );
    let by_function = control_events_by_function(&events);
    let dominators = BlockRelation::dominators(db);
    let mut results = Vec::new();
    let mut truncated = false;

    'functions: for function_events in by_function.values() {
        for site in function_events.chunk_by(|a, b| a.site == b.site) {
            let Some(protected) = ProtectedSite::matching(site, &query.event) else {
                continue;
            };
            let event = protected.event;
            observe_events(1);
            let coverage = relation_coverage(
                function_events
                    .iter()
                    .filter(|candidate| guard_candidate(candidate, event, query, &dominators)),
                event,
                &dominators,
            );
            let (event, coverage) = protected.coverage(coverage);
            match coverage {
                RelationCoverage::Established => continue,
                RelationCoverage::NotEstablished(_) if !query.report_unknown_coverage => continue,
                RelationCoverage::NotEstablished(_) | RelationCoverage::Refuted { .. } => {}
            }
            if results.len() >= query.max_paths {
                truncated = true;
                break 'functions;
            }
            match coverage {
                RelationCoverage::NotEstablished(reason) => results.push(unknown_control_result(
                    db,
                    event,
                    PolicyOperation::ControlFlowMissingGuard,
                    query_digest,
                    vec![
                        ("policy", "missing_guard".to_string()),
                        ("required_guard", query.guard.values().join(",")),
                        ("dominance_evidence", reason.to_string()),
                        ("requested_max_depth", query.max_depth.to_string()),
                    ],
                )),
                _ => results.push(
                    control_violation(
                        db,
                        event,
                        PolicyOperation::ControlFlowMissingGuard,
                        query_digest,
                        vec![
                            ("policy", "missing_guard".to_string()),
                            ("required_guard", query.guard.values().join(",")),
                            ("uncovered_path", format!("entry -> {}", event.target_label)),
                            (
                                "dominance_evidence",
                                coverage
                                    .refuted_evidence(DOMINANCE_NO_CANDIDATE)
                                    .to_string(),
                            ),
                            ("requested_max_depth", query.max_depth.to_string()),
                        ],
                    )
                    .with_path_evidence(
                        ["entry".to_string(), event.target_label.clone()],
                        PolicyEvidenceEdgeKind::Control,
                    ),
                ),
            }
        }
    }

    if truncated && let Some(last) = results.pop() {
        results.push(last.with_budget_exceeded("control_flow_query_budget"));
    }

    results
}

/// Reason a guard contract was refuted for one operation.
const REASON_GUARD_MISSING: &str = "guard_missing";
const REASON_GUARD_NOT_ORDERED_BEFORE: &str = "guard_not_ordered_before";
const REASON_GUARD_DOES_NOT_DOMINATE: &str = "guard_does_not_dominate";
const REASON_RESULT_NEVER_TESTED: &str = "result_never_tested";
const REASON_ERROR_PATH_REACHES_OPERATION: &str = "error_path_reaches_operation";
/// Reason a guard contract could not be decided for one operation.
const REASON_AMBIGUOUS_ERROR_DEFINITION: &str = "ambiguous_error_definition";
const REASON_PARTIAL_NIL_TEST: &str = "partial_nil_test";
const REASON_UNRECOGNIZED_ERROR_TEST: &str = "unrecognized_error_test";
const REASON_MISSING_BRANCH_BLOCK: &str = "missing_branch_block";
const REASON_MISSING_ERROR_EDGE: &str = "missing_error_edge";
const REASON_MISSING_GUARD_OPERATION: &str = "missing_guard_operation";
/// Reason a guard contract was proved for one operation.
const REASON_GUARD_DOMINATES_OPERATION: &str = "guard_dominates_operation";
const REASON_CHECKED_ERROR_EXITS: &str = "checked_error_exits";
/// Budget label for the bounded error-path search.
const BUDGET_ERROR_PATH_SEARCH: &str = "guard_outcome_error_path_budget";
const BUDGET_GUARD_OUTCOME_QUERY: &str = "guard_outcome_query_budget";
/// Identity binding a covered result claims. Without an `argument_binding` the
/// query never relates the guard's argument to the operation's, so a covered
/// result says so instead of implying it checked.
const IDENTITY_UNCHECKED: &str = "unchecked";
const IDENTITY_SAME_PLACE: &str = "same_place";
const IDENTITY_PROJECTION_EXTENSION: &str = "projection_extension";
const IDENTITY_MUST_ALIAS: &str = "must_alias";
/// Reason an identity binding was refuted or could not be decided.
const REASON_IDENTITY_MISMATCH: &str = "identity_mismatch";
const REASON_IDENTITY_REASSIGNED: &str = "identity_reassigned";
const REASON_ALIAS_INDETERMINATE: &str = "alias_indeterminate";
const REASON_ARGUMENT_POSITION_OUT_OF_RANGE: &str = "argument_position_out_of_range";
const REASON_CROSS_BODY_IDENTITY: &str = "cross_body_identity";
/// Blocks the bounded error-path search may visit before giving up.
const MAX_ERROR_PATH_BLOCKS: usize = 4_096;

fn guard_outcome_results(
    db: &AnalysisDb,
    query: &GuardQuery,
    query_digest: &str,
) -> Vec<PolicyResult> {
    if query.max_depth == 0
        || query.max_paths == 0
        || query.event.kind() != EventPatternKind::Call
        || query.guard.kind() != GuardPatternKind::CallAny
    {
        return Vec::new();
    }

    let events = ordered_control_call_events(
        db,
        query.minimum_precision,
        ControlProof::Guard(&query.guard),
    );
    let by_function = control_events_by_function(&events);
    let dominators = BlockRelation::dominators(db);
    let index = GuardOutcomeIndex::new(db);
    let mut results = Vec::new();
    let mut truncated = false;
    // ControlOrder includes the stable site key, so all roles of a
    // protected operation are adjacent. A refuted direct guard is still
    // a violation, but a proof must cover scheduled work as well.
    'functions: for function_events in by_function.values() {
        let mut offset = 0;
        for site in function_events.chunk_by(|a, b| a.site == b.site) {
            let position = offset;
            offset += site.len();
            let Some(ProtectedSite { event, scheduled }) =
                ProtectedSite::matching(site, &query.event)
            else {
                continue;
            };
            observe_events(1);
            if results.len() >= query.max_paths {
                truncated = true;
                break 'functions;
            }
            let verdict = guard_verdict(
                db,
                function_events,
                position,
                event,
                query,
                &dominators,
                &index,
            );
            let (event, verdict) = if verdict.outcome == PolicyOutcome::Covered
                && let Some(scheduled) = scheduled
            {
                (
                    scheduled,
                    GuardVerdict::unknown(SCHEDULED_CALLBACK, SCHEDULED_CALLBACK),
                )
            } else {
                (event, verdict)
            };
            results.push(guard_outcome_result(
                db,
                event,
                query,
                query_digest,
                verdict,
            ));
        }
    }

    if truncated && let Some(mut last) = results.pop() {
        last.set_status(PolicyStatus::BudgetExceeded);
        last.push_evidence("budget", BUDGET_GUARD_OUTCOME_QUERY);
        results.push(last);
    }

    results
}

/// One operation's decision under a guard contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GuardVerdict {
    outcome: PolicyOutcome,
    reason: &'static str,
    dominance: &'static str,
    identity: &'static str,
    budget: Option<&'static str>,
}

impl GuardVerdict {
    fn covered(reason: &'static str) -> Self {
        Self {
            outcome: PolicyOutcome::Covered,
            reason,
            dominance: DOMINANCE_FROM_RELATION,
            identity: IDENTITY_UNCHECKED,
            budget: None,
        }
    }

    fn violation(reason: &'static str, dominance: &'static str) -> Self {
        Self {
            outcome: PolicyOutcome::Violation,
            reason,
            dominance,
            identity: IDENTITY_UNCHECKED,
            budget: None,
        }
    }

    fn unknown(reason: &'static str, dominance: &'static str) -> Self {
        Self {
            outcome: PolicyOutcome::Unknown,
            reason,
            dominance,
            identity: IDENTITY_UNCHECKED,
            budget: None,
        }
    }

    fn with_budget(mut self, budget: &'static str) -> Self {
        self.budget = Some(budget);
        self
    }

    fn with_identity(mut self, identity: &'static str) -> Self {
        self.identity = identity;
        self
    }

    /// Preference when several guards answer for the same operation: a proof
    /// wins, and "could not decide" outranks a refutation so one unevaluated
    /// guard never turns into a claimed violation.
    fn rank(self) -> u8 {
        match self.outcome {
            PolicyOutcome::Covered => 0,
            PolicyOutcome::Unknown | PolicyOutcome::NotAnalyzed => 1,
            PolicyOutcome::Violation => 2,
        }
    }
}

fn guard_candidate(
    candidate: &ControlCallEvent,
    event: &ControlCallEvent,
    query: &GuardQuery,
    dominators: &BlockRelation,
) -> bool {
    !candidate.scheduled
        && candidate.site != event.site
        && guard_matches_event(candidate, &query.guard)
        && (candidate.order < event.order || dominators.proves_block_order(candidate, event))
}

fn guard_verdict(
    db: &AnalysisDb,
    function_events: &[&ControlCallEvent],
    position: usize,
    event: &ControlCallEvent,
    query: &GuardQuery,
    dominators: &BlockRelation,
    index: &GuardOutcomeIndex<'_>,
) -> GuardVerdict {
    if event.scheduled {
        return GuardVerdict::unknown(SCHEDULED_CALLBACK, SCHEDULED_CALLBACK);
    }
    let mut best: Option<GuardVerdict> = None;
    for candidate in function_events
        .iter()
        .filter(|candidate| guard_candidate(candidate, event, query, dominators))
    {
        let verdict = guard_candidate_verdict(db, candidate, event, query, dominators, index);
        if best.is_none_or(|current| verdict.rank() < current.rank()) {
            best = Some(verdict);
        }
        if best.is_some_and(|current| current.rank() == 0) {
            break;
        }
    }

    best.unwrap_or_else(|| {
        let guard_exists_later = function_events[position..].iter().any(|candidate| {
            !candidate.scheduled
                && candidate.site != event.site
                && guard_matches_event(candidate, &query.guard)
        });
        if guard_exists_later {
            GuardVerdict::violation(REASON_GUARD_NOT_ORDERED_BEFORE, DOMINANCE_NO_CANDIDATE)
        } else {
            GuardVerdict::violation(REASON_GUARD_MISSING, DOMINANCE_NO_CANDIDATE)
        }
    })
}

fn guard_candidate_verdict(
    db: &AnalysisDb,
    candidate: &ControlCallEvent,
    event: &ControlCallEvent,
    query: &GuardQuery,
    dominators: &BlockRelation,
    index: &GuardOutcomeIndex<'_>,
) -> GuardVerdict {
    match dominators.answer(candidate, event) {
        DominanceAnswer::Unknown(reason) => return GuardVerdict::unknown(reason, reason),
        DominanceAnswer::DoesNotHold => {
            return GuardVerdict::violation(
                REASON_GUARD_DOES_NOT_DOMINATE,
                DOMINANCE_FROM_RELATION,
            );
        }
        DominanceAnswer::Holds => {}
    }
    let control = if query.require_checked_error {
        checked_error_verdict(db, candidate, event, dominators, index)
    } else {
        GuardVerdict::covered(REASON_GUARD_DOMINATES_OPERATION)
    };
    let Some(binding) = query.argument_binding else {
        return control;
    };
    if control.outcome != PolicyOutcome::Covered {
        return control;
    }
    match identity_answer(db, candidate, event, binding, index, dominators) {
        IdentityAnswer::Bound(identity) => control.with_identity(identity),
        IdentityAnswer::Mismatch(reason) => {
            GuardVerdict::violation(reason, DOMINANCE_FROM_RELATION).with_identity(reason)
        }
        IdentityAnswer::Indeterminate(reason) => {
            GuardVerdict::unknown(reason, DOMINANCE_FROM_RELATION).with_identity(reason)
        }
    }
}

/// Whether the value the guard authorized is the value the operation consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityAnswer {
    /// Bound, carrying the label naming how it was established.
    Bound(&'static str),
    /// Refuted: the two arguments are different values.
    Mismatch(&'static str),
    /// Could not be decided; the reason names what was missing.
    Indeterminate(&'static str),
}

// A spread can contribute zero or many arguments. Subsequent
// positions in the syntax need not match runtime positions.
fn spread_before_or_at(db: &AnalysisDb, call: &ControlCallEvent, position: usize) -> bool {
    call.arguments[..=position].iter().any(|id| {
        place_by_id(db, *id).is_some_and(|place| {
            place.projections.iter().any(|p| {
                matches!(p, PlaceProjection::IndexUnknown { evidence } if evidence == "spread argument")
            })
        })
    })
}

/// Relates one guard argument to one protected-call argument.
///
/// Cheapest evidence first: the same place, then a projection of the same
/// place, then a must-alias answer. A flow-sensitivity gate runs afterwards
/// because alias answers are flow-insensitive and say nothing about *when* two
/// places held the same value.
fn identity_answer(
    db: &AnalysisDb,
    candidate: &ControlCallEvent,
    event: &ControlCallEvent,
    binding: ArgumentBinding,
    index: &GuardOutcomeIndex<'_>,
    dominators: &BlockRelation,
) -> IdentityAnswer {
    if candidate.remapped_arguments || event.remapped_arguments {
        return IdentityAnswer::Indeterminate(REASON_ALIAS_INDETERMINATE);
    }
    let (Some(guard_argument), Some(event_argument)) = (
        candidate.arguments.get(binding.guard_position).copied(),
        event.arguments.get(binding.event_position).copied(),
    ) else {
        return IdentityAnswer::Indeterminate(REASON_ARGUMENT_POSITION_OUT_OF_RANGE);
    };

    if index.ts_spans.contains_key(&candidate.body)
        && (spread_before_or_at(db, candidate, binding.guard_position)
            || spread_before_or_at(db, event, binding.event_position))
    {
        return IdentityAnswer::Indeterminate(REASON_ALIAS_INDETERMINATE);
    }

    let bound = match place_relation(db, guard_argument, event_argument) {
        PlaceRelation::Same => IdentityAnswer::Bound(IDENTITY_SAME_PLACE),
        PlaceRelation::ProjectionExtension => IdentityAnswer::Bound(IDENTITY_PROJECTION_EXTENSION),
        PlaceRelation::Unrelated => match alias_status(db, guard_argument, event_argument) {
            Some(AliasStatus::MustAlias) => IdentityAnswer::Bound(IDENTITY_MUST_ALIAS),
            Some(AliasStatus::NoAlias) => IdentityAnswer::Mismatch(REASON_IDENTITY_MISMATCH),
            _ => IdentityAnswer::Indeterminate(REASON_ALIAS_INDETERMINATE),
        },
    };
    let IdentityAnswer::Bound(_) = bound else {
        return bound;
    };

    match reassignment_between(db, candidate, event, binding, index, dominators) {
        Reassignment::None => bound,
        Reassignment::FromDistinctRoot => IdentityAnswer::Mismatch(REASON_IDENTITY_REASSIGNED),
        Reassignment::Unknown => IdentityAnswer::Indeterminate(REASON_IDENTITY_REASSIGNED),
        Reassignment::Unreadable => IdentityAnswer::Indeterminate(REASON_CROSS_BODY_IDENTITY),
    }
}

/// How two argument places relate structurally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaceRelation {
    Same,
    /// The consumed place is a projection of the authorized one, such as
    /// `actor.TenantID` after `actor` was authorized.
    ProjectionExtension,
    Unrelated,
}

fn place_relation(db: &AnalysisDb, authorized: PlaceId, consumed: PlaceId) -> PlaceRelation {
    if authorized == consumed {
        return PlaceRelation::Same;
    }
    let (Some(authorized), Some(consumed)) =
        (place_by_id(db, authorized), place_by_id(db, consumed))
    else {
        return PlaceRelation::Unrelated;
    };
    if authorized.root == consumed.root
        && consumed.projections.len() > authorized.projections.len()
        && consumed.projections.starts_with(&authorized.projections)
    {
        return PlaceRelation::ProjectionExtension;
    }
    PlaceRelation::Unrelated
}

fn alias_status(db: &AnalysisDb, left: PlaceId, right: PlaceId) -> Option<AliasStatus> {
    let wanted = [
        (AliasOperand::Place(left), AliasOperand::Place(right)),
        (AliasOperand::Place(right), AliasOperand::Place(left)),
    ];
    db.alias_answers()
        .iter()
        .find(|answer| wanted.contains(&(answer.left, answer.right)))
        .map(|answer| answer.status)
}

/// Whether either bound place's root was written between the guard and the
/// protected call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reassignment {
    None,
    /// The write's source is a place with a different root, so the authorized
    /// value is provably not the consumed one.
    FromDistinctRoot,
    /// A write happened but its source cannot be attributed.
    Unknown,
    /// The two calls are not in one body, so no ordered walk exists.
    Unreadable,
}

// Repeated reads can invoke a getter twice. Only a known own data
// property of a local aggregate can support projected identity here.
fn known_data_property(
    db: &AnalysisDb,
    place: &PlaceFact,
    before: &[&MirOperation],
    guard: &ControlCallEvent,
    index: &GuardOutcomeIndex<'_>,
    dominators: &BlockRelation,
) -> bool {
    let [PlaceProjection::Property(key) | PlaceProjection::IndexKnown(key)] =
        place.projections.as_slice()
    else {
        return false;
    };
    for step in before.iter().rev() {
        // A call can install an accessor. Deletion can expose an
        // inherited one, even when the optional chain ends in a temporary.
        if may_change_property(step) {
            return false;
        }
        let Some((id, value)) = assigned_place_and_value(step) else {
            continue;
        };
        let Some(dest) = place_by_id(db, id) else {
            continue;
        };
        if value.is_some_and(|v| exposes_root(db, v, &place.root)) {
            return false;
        }
        if dest.root != place.root || !dest.projections.is_empty() {
            continue;
        }
        // The last aggregate in the lowering stream may be installed
        // on only one arm. It must reach every execution of the guard.
        let (Some(&definition), Some(read)) =
            (index.blocks.get(&(step.body, step.id)), guard.block)
        else {
            return false;
        };
        if !matches!(
            dominators.answer_for_blocks(definition, read),
            DominanceAnswer::Holds
        ) {
            return false;
        }
        let Some(MirValue::Aggregate { fields, .. }) = value else {
            return false;
        };
        return fields
            .iter()
            .rev()
            .find(|field| field.name.is_none() || field.name.as_ref() == Some(key))
            .is_some_and(|field| {
                field.name.is_some()
                    && matches!(
                        field.value,
                        MirValue::Literal { .. } | MirValue::Place(_) | MirValue::Aggregate { .. }
                    )
            });
    }
    false
}

fn may_change_property(step: &MirOperation) -> bool {
    matches!(
        step.kind,
        MirOperationKind::Call { .. }
            | MirOperationKind::Assign {
                mode: AssignMode::UnknownWrite,
                ..
            }
    )
}

/// A copy can make the local aggregate available to a guard or to
/// implicitly invoked code outside this body. A field read alone does
/// not expose its containing object.
fn exposes_root(db: &AnalysisDb, value: &MirValue, root: &PlaceRoot) -> bool {
    match value {
        MirValue::Place(id) => place_by_id(db, *id)
            .is_some_and(|place| &place.root == root && place.projections.is_empty()),
        MirValue::Aggregate { fields, .. } => fields
            .iter()
            .any(|field| exposes_root(db, &field.value, root)),
        _ => false,
    }
}

fn reassignment_between(
    db: &AnalysisDb,
    candidate: &ControlCallEvent,
    event: &ControlCallEvent,
    binding: ArgumentBinding,
    index: &GuardOutcomeIndex<'_>,
    dominators: &BlockRelation,
) -> Reassignment {
    if candidate.body != event.body {
        return Reassignment::Unreadable;
    }
    let Some(operations) = index.operations.get(&candidate.body) else {
        return Reassignment::Unreadable;
    };
    let (Some(start), Some(end)) = (
        operations
            .iter()
            .position(|operation| operation.id == candidate.operation),
        operations
            .iter()
            .position(|operation| operation.id == event.operation),
    ) else {
        return Reassignment::Unreadable;
    };
    let arguments = [
        candidate.arguments[binding.guard_position],
        event.arguments[binding.event_position],
    ]
    .map(|id| place_by_id(db, id));
    let roots = arguments
        .iter()
        .flatten()
        .map(|place| place.root.clone())
        .collect::<Vec<_>>();
    // A write through a different binding can change a property read on
    // either side of the check. Distinct names do not prove disjointness.
    let projected = index.ts_spans.contains_key(&candidate.body)
        && arguments
            .iter()
            .flatten()
            .any(|place| !place.projections.is_empty());
    if projected {
        // The guard itself runs after the first read. A method can
        // change its receiver and another argument can carry an alias.
        if !candidate.direct_identifier || candidate.arguments.len() != 1 {
            return Reassignment::Unknown;
        }
        if arguments.iter().flatten().any(|place| {
            !place.projections.is_empty()
                && !known_data_property(
                    db,
                    place,
                    &operations[..start],
                    candidate,
                    index,
                    dominators,
                )
        }) {
            return Reassignment::Unknown;
        }
        // Code outside the current body may mutate the receiver while
        // execution is suspended, even without an intervening call.
        if let Some(edges) = index.suspensions.get(&candidate.body) {
            let (Some(from), Some(to)) = (candidate.block, event.block) else {
                return Reassignment::Unknown;
            };
            if edges.iter().any(|&(suspend, resume)| {
                !matches!(index.reaches(from, suspend), BlockReach::DoesNotReach)
                    && !matches!(index.reaches(resume, to), BlockReach::DoesNotReach)
            }) {
                return Reassignment::Unknown;
            }
        }
    }
    let captured = index.captures.get(&candidate.body).is_some_and(|places| {
        places
            .iter()
            .any(|id| place_by_id(db, *id).is_some_and(|p| roots.contains(&p.root)))
    });
    // A nested body can run implicitly, for instance through a getter
    // or a coercion. Its write need not have an explicit call operation
    // between the guard and event in this body's MIR.
    let mut answer = if roots
        .iter()
        .any(|root| index.has_nonlocal_write(candidate.body, root))
        || (projected && index.has_nested_property_write(candidate.body))
    {
        Reassignment::Unknown
    } else {
        Reassignment::None
    };
    let ts = index.ts_spans.contains_key(&candidate.body);
    for (position, operation) in operations.iter().enumerate() {
        if position == start || position == end {
            continue;
        }
        let assignment = assigned_place_and_value(operation)
            .and_then(|(id, value)| Some((place_by_id(db, id)?, value)))
            .filter(|(written, value)| {
                roots.contains(&written.root)
                    || (projected
                        && (!written.projections.is_empty()
                            || value.is_some_and(|v| {
                                roots.iter().any(|root| exposes_root(db, v, root))
                            })))
            });
        if assignment.is_none()
            // Calls can mutate a projected value through the receiver,
            // an argument or a captured alias, including built-in methods.
            && !((captured || projected) && matches!(operation.kind, MirOperationKind::Call { .. }))
            // Optional deletion evaluates to a temporary on the joined
            // path, so its destination may no longer be a projection.
            && !(projected && matches!(operation.kind, MirOperationKind::Assign { mode: AssignMode::UnknownWrite, .. }))
            && !index
                .unknown_writes
                .contains(&(operation.body, operation.id))
        {
            continue;
        }
        // JS evaluates arguments left to right. A write in a later
        // argument can follow the bound read even though it precedes the
        // invocation. MIR records the call span, not each argument's end.
        // Check both calls before excluding writes preceding the guard.
        let inside = |call: &MirOperation| {
            call.span.start_byte <= operation.span.start_byte
                && operation.span.end_byte <= call.span.end_byte
        };
        if ts
            && ((binding.guard_position + 1 < candidate.arguments.len()
                && inside(operations[start]))
                || (binding.event_position + 1 < event.arguments.len() && inside(operations[end])))
        {
            return Reassignment::Unknown;
        }
        // A switch test or deferred JSX key can put a write between
        // these calls even when the MIR list puts it outside the pair.
        // The union of transform orders can show a possible write, but
        // cannot prove that every order consumes the replacement.
        if position < start || position > end {
            if index.may_intervene(operations, start, position, end) {
                return Reassignment::Unknown;
            }
            continue;
        }
        let Some((written, value)) = assignment else {
            return Reassignment::Unknown;
        };
        // A conditional write can invalidate a proof, but cannot prove
        // replacement along every path to the protected operation.
        if ts
            && !matches!(
                (index.blocks.get(&(operation.body, operation.id)), event.block),
                (Some(&block), Some(to)) if matches!(dominators.answer_for_blocks(block, to), DominanceAnswer::Holds)
            )
        {
            return Reassignment::Unknown;
        }
        let Some(MirValue::Place(source)) = value else {
            return Reassignment::Unknown;
        };
        let Some(place) = place_by_id(db, *source) else {
            return Reassignment::Unknown;
        };
        // A different TS name can be a copy of the guarded value.
        // Neither a write to a sibling property nor an iterator's
        // element establishes a replacement of the bound value.
        if place.root == written.root
            || (ts
                && (!roots.contains(&written.root)
                    || !written.projections.is_empty()
                    || !place.projections.is_empty()
                    || alias_status(db, candidate.arguments[binding.guard_position], *source)
                        != Some(AliasStatus::NoAlias)))
        {
            return Reassignment::Unknown;
        }
        answer = Reassignment::FromDistinctRoot;
    }
    answer
}

fn assigned_place_and_value(operation: &MirOperation) -> Option<(PlaceId, Option<&MirValue>)> {
    match &operation.kind {
        MirOperationKind::Assign { place, value, .. }
        | MirOperationKind::Bind { place, value }
        | MirOperationKind::Write { place, value } => Some((*place, Some(value))),
        MirOperationKind::Call { return_place, .. } => Some((*return_place, None)),
        _ => None,
    }
}

/// Decides whether the guard's returned error is tested and its error path
/// leaves before the protected operation.
fn checked_error_verdict(
    db: &AnalysisDb,
    candidate: &ControlCallEvent,
    event: &ControlCallEvent,
    dominators: &BlockRelation,
    index: &GuardOutcomeIndex<'_>,
) -> GuardVerdict {
    let Some(result_place) = candidate.result else {
        return GuardVerdict::violation(REASON_RESULT_NEVER_TESTED, DOMINANCE_FROM_RELATION);
    };
    let Some(event_block) = event.block else {
        return GuardVerdict::unknown(DOMINANCE_MISSING_BLOCK_IDS, DOMINANCE_MISSING_BLOCK_IDS);
    };
    let Some(operations) = index.operations.get(&candidate.body) else {
        return GuardVerdict::unknown(REASON_MISSING_GUARD_OPERATION, DOMINANCE_FROM_RELATION);
    };
    let Some(guard_position) = operations
        .iter()
        .position(|operation| operation.id == candidate.operation)
    else {
        return GuardVerdict::unknown(REASON_MISSING_GUARD_OPERATION, DOMINANCE_FROM_RELATION);
    };

    let mut ambiguous = false;
    for (branch_position, branch) in operations.iter().enumerate().skip(guard_position + 1) {
        let MirOperationKind::Branch {
            predicate_place: Some(predicate),
            nil_test,
            ..
        } = branch.kind
        else {
            continue;
        };
        match definition_reaching(
            &operations[..branch_position],
            predicate,
            result_place,
            candidate.site,
        ) {
            DefinitionReach::Elsewhere => {
                if index.ts_spans.contains_key(&candidate.body)
                    && stored_guard_result(
                        db,
                        &operations[..branch_position],
                        predicate,
                        result_place,
                        candidate.site,
                    )
                {
                    ambiguous = true;
                }
                continue;
            }
            DefinitionReach::Ambiguous => {
                ambiguous = true;
                continue;
            }
            DefinitionReach::FromGuard => {}
        }
        // A nested body, including a getter, can replace the result
        // without an assignment in the operation stream of this body.
        // Direct eval can also replace a binding without a named write.
        if operations.iter().enumerate().any(|(position, op)| {
            if position == guard_position || position == branch_position {
                return false;
            }
            let unknown = index.unknown_writes.contains(&(op.body, op.id));
            if (guard_position..branch_position).contains(&position) {
                return unknown;
            }
            // Later case tests can execute before a default arm. Check
            // writes outside the textual window in execution order.
            index.ts_spans.contains_key(&candidate.body)
                && (unknown || writes_place(op, predicate))
                && index.may_intervene(operations, guard_position, position, branch_position)
        }) || place_by_id(db, predicate)
            .is_some_and(|place| index.has_nonlocal_write(candidate.body, &place.root))
        {
            ambiguous = true;
            continue;
        }
        let Some(nil_test) = nil_test else {
            return GuardVerdict::unknown(REASON_UNRECOGNIZED_ERROR_TEST, DOMINANCE_FROM_RELATION);
        };
        if !nil_test.proves_non_nil() {
            return GuardVerdict::unknown(REASON_PARTIAL_NIL_TEST, DOMINANCE_FROM_RELATION);
        }
        let Some(branch_block) = index.blocks.get(&(candidate.body, branch.id)).copied() else {
            return GuardVerdict::unknown(REASON_MISSING_BRANCH_BLOCK, DOMINANCE_FROM_RELATION);
        };
        // A caught throw can bypass the assignment even though the
        // invocation itself dominates the test. Require the definition
        // carrying the successful return to reach every path to the test.
        if index.ts_spans.contains_key(&candidate.body)
            && let Some(write) = operations[..branch_position]
                .iter()
                .rev()
                .find(|op| writes_place(op, predicate))
            && !index
                .blocks
                .get(&(write.body, write.id))
                .is_some_and(|&block| {
                    matches!(
                        dominators.answer_for_blocks(block, branch_block),
                        DominanceAnswer::Holds
                    )
                })
        {
            ambiguous = true;
            continue;
        }
        match dominators.answer_for_blocks(branch_block, event_block) {
            DominanceAnswer::Holds => {}
            DominanceAnswer::DoesNotHold => continue,
            DominanceAnswer::Unknown(reason) => return GuardVerdict::unknown(reason, reason),
        }
        let Some(error_block) = index.error_edge_target(branch_block, nil_test) else {
            return GuardVerdict::unknown(REASON_MISSING_ERROR_EDGE, DOMINANCE_FROM_RELATION);
        };
        return match index.reaches(error_block, event_block) {
            // Entering a finalizer does not choose which incoming
            // completion it resumes. A path through its synthetic exit
            // alone cannot refute a checked return or throw.
            BlockReach::Reaches
                if index.ts_spans.contains_key(&candidate.body)
                    && dominators.orders.paths.contains_key(&event_block)
                    && !matches!(
                        index.search(error_block, event_block, false),
                        BlockReach::Reaches
                    ) =>
            {
                GuardVerdict::unknown("shared_finally_completion", DOMINANCE_FROM_RELATION)
            }
            BlockReach::Reaches => GuardVerdict::violation(
                REASON_ERROR_PATH_REACHES_OPERATION,
                DOMINANCE_FROM_RELATION,
            ),
            BlockReach::DoesNotReach => GuardVerdict::covered(REASON_CHECKED_ERROR_EXITS),
            BlockReach::BudgetExceeded => {
                GuardVerdict::unknown(BUDGET_ERROR_PATH_SEARCH, DOMINANCE_FROM_RELATION)
                    .with_budget(BUDGET_ERROR_PATH_SEARCH)
            }
        };
    }

    if ambiguous {
        return GuardVerdict::unknown(REASON_AMBIGUOUS_ERROR_DEFINITION, DOMINANCE_FROM_RELATION);
    }
    GuardVerdict::violation(REASON_RESULT_NEVER_TESTED, DOMINANCE_FROM_RELATION)
}

/// Where the value a branch tests was last defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefinitionReach {
    /// The last write between the guard and the branch carried the guard's result.
    FromGuard,
    /// The place was written from another source, or written in a way the MIR
    /// cannot attribute. Go block scope is not modelled, so a shadowed variable
    /// of the same name lands here rather than being called a different value.
    Ambiguous,
    /// No write links this place to the guard at all.
    Elsewhere,
}

/// Walks the operations that precede a branch, in order, and reports where the
/// value the branch tests came from.
///
/// The window ends just before the branch and starts at the body's first
/// operation: a language may order a call's binding before the call itself
/// (Go's `err := f()` lowers the binding at the statement's span and the call at
/// the callee's), so anchoring the window at the guard call would miss it.
///
/// A place is only *ambiguous* when it carried the guard's result at some point
/// and something else overwrote it; a place that was never linked to the guard
/// is simply testing something else.
fn definition_reaching(
    window: &[&MirOperation],
    predicate: PlaceId,
    result_place: PlaceId,
    site: CallSiteId,
) -> DefinitionReach {
    let writes = window
        .iter()
        .filter(|operation| writes_place(operation, predicate))
        .collect::<Vec<_>>();
    let Some(last) = writes.last() else {
        return if predicate == result_place {
            DefinitionReach::FromGuard
        } else {
            DefinitionReach::Elsewhere
        };
    };
    if classify_write(last, result_place, site) == DefinitionReach::FromGuard {
        return DefinitionReach::FromGuard;
    }
    let ever_held_guard_result = predicate == result_place
        || writes
            .iter()
            .any(|write| classify_write(write, result_place, site) == DefinitionReach::FromGuard);
    if ever_held_guard_result {
        DefinitionReach::Ambiguous
    } else {
        DefinitionReach::Elsewhere
    }
}

/// A JS property assignment first saves the expression result, then
/// writes that temporary through the reference. The test can observe
/// the result, but a setter, conversion or alias can change the read.
fn stored_guard_result(
    db: &AnalysisDb,
    window: &[&MirOperation],
    predicate: PlaceId,
    result_place: PlaceId,
    site: CallSiteId,
) -> bool {
    // An optional chain assigns either the property or undefined to
    // the branch temporary. A possible match only prevents a false
    // violation. It cannot prove the property still holds the result.
    let reads = std::iter::once(predicate)
        .chain(window.iter().filter_map(|op| {
            let (dst, Some(MirValue::Place(source))) = assigned_place_and_value(op)? else {
                return None;
            };
            (dst == predicate).then_some(*source)
        }))
        .collect::<Vec<_>>();
    // Both operations have the assignment span. Their stable IDs can
    // order either one first, so follow the temporary in either order.
    window.iter().any(|write| {
        let MirOperationKind::Assign {
            place,
            value: MirValue::Place(temporary),
            mode: AssignMode::ProjectionMutation,
        } = write.kind
        else {
            return false;
        };
        reads.iter().any(|&read| same_js_property(db, read, place))
            && window.iter().any(|definition| {
                definition.span == write.span
                    && writes_place(definition, temporary)
                    && classify_write(definition, result_place, site) == DefinitionReach::FromGuard
            })
    })
}

// A static string index and a dotted property select the same JS key.
fn same_js_property(db: &AnalysisDb, read: PlaceId, written: PlaceId) -> bool {
    if read == written {
        return true;
    }
    let (Some(a), Some(b)) = (place_by_id(db, read), place_by_id(db, written)) else {
        return false;
    };
    a.root == b.root
        && a.projections.len() == b.projections.len()
        && a.projections
            .iter()
            .zip(&b.projections)
            .all(|(a, b)| match (a, b) {
                (PlaceProjection::Property(x), PlaceProjection::IndexKnown(y))
                | (PlaceProjection::IndexKnown(x), PlaceProjection::Property(y)) => x == y,
                _ => a == b,
            })
}

fn writes_place(operation: &MirOperation, place: PlaceId) -> bool {
    match &operation.kind {
        MirOperationKind::Assign { place: target, .. }
        | MirOperationKind::Bind { place: target, .. }
        | MirOperationKind::Write { place: target, .. } => *target == place,
        MirOperationKind::Call { return_place, .. } => *return_place == place,
        _ => false,
    }
}

fn classify_write(
    operation: &MirOperation,
    result_place: PlaceId,
    site: CallSiteId,
) -> DefinitionReach {
    match &operation.kind {
        MirOperationKind::Call {
            site: written_by, ..
        } => {
            if *written_by == site {
                DefinitionReach::FromGuard
            } else {
                DefinitionReach::Ambiguous
            }
        }
        MirOperationKind::Assign { value, mode, .. } => {
            if matches!(
                mode,
                AssignMode::UnknownWrite | AssignMode::PartialWrite | AssignMode::Simultaneous
            ) {
                DefinitionReach::Ambiguous
            } else {
                classify_value(value, result_place, site)
            }
        }
        MirOperationKind::Bind { value, .. } => classify_value(value, result_place, site),
        _ => DefinitionReach::Ambiguous,
    }
}

fn classify_value(value: &MirValue, result_place: PlaceId, site: CallSiteId) -> DefinitionReach {
    match value {
        MirValue::Place(place) if *place == result_place => DefinitionReach::FromGuard,
        MirValue::CallReturn(call) if *call == site => DefinitionReach::FromGuard,
        _ => DefinitionReach::Ambiguous,
    }
}

/// Result of a bounded search from the guard's error edge to the operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockReach {
    Reaches,
    DoesNotReach,
    BudgetExceeded,
}

/// Facts a guard-outcome evaluation needs, built once per query.
struct GuardOutcomeIndex<'a> {
    /// MIR operations per body, in evaluation order.
    operations: BTreeMap<MirBodyId, Vec<&'a MirOperation>>,
    captures: BTreeMap<MirBodyId, BTreeSet<PlaceId>>,
    /// Assignments to names outside a TS body's own parameters and locals.
    /// Index by file and name so sibling functions don't affect local roots.
    free_writes: BTreeMap<FileId, BTreeMap<&'a str, Vec<u32>>>,
    property_writes: BTreeMap<FileId, Vec<(MirBodyId, u32)>>,
    ts_spans: BTreeMap<MirBodyId, &'a crate::core::Span>,
    blocks: BTreeMap<(MirBodyId, MirOpId), BasicBlockId>,
    /// Unsupported writes such as destructuring with no known set of roots.
    unknown_writes: BTreeSet<(MirBodyId, MirOpId)>,
    /// A nested direct eval can write any binding of an enclosing body.
    eval_sites: BTreeMap<FileId, Vec<(MirBodyId, u32)>>,
    suspensions: BTreeMap<MirBodyId, Vec<(BasicBlockId, BasicBlockId)>>,
    /// Normal-control successors, used for the error-path search.
    successors: BTreeMap<BasicBlockId, Vec<(BasicBlockId, CfgEdgeKind)>>,
    /// Normal-control condition edges, used to name the error edge.
    condition_edges: BTreeMap<BasicBlockId, Vec<(CfgEdgeKind, BasicBlockId)>>,
}

impl<'a> GuardOutcomeIndex<'a> {
    fn new(db: &'a AnalysisDb) -> Self {
        let mut operations = BTreeMap::<MirBodyId, Vec<&'a MirOperation>>::new();
        for operation in db.mir_operations() {
            operations
                .entry(operation.body)
                .or_default()
                .push(operation);
        }
        let mut captures = BTreeMap::<MirBodyId, BTreeSet<PlaceId>>::new();
        let mut free_writes = BTreeMap::<FileId, BTreeMap<&str, Vec<u32>>>::new();
        let mut property_writes = BTreeMap::<FileId, Vec<_>>::new();
        let mut ts_spans = BTreeMap::new();
        for body in db.mir_bodies() {
            if let Some(steps) = operations.get_mut(&body.id) {
                if body.language.is_ts_family() {
                    // TS ordinals are source offsets. The lowering stream
                    // evaluates argument writes before invoking the call.
                    steps.sort_by_key(|operation| operation.id);
                    ts_spans.insert(body.id, &body.span);
                    for step in steps {
                        // An implicit getter or coercion can run a nested
                        // call that mutates a captured object without a
                        // property assignment in either body.
                        if may_change_property(step) {
                            property_writes
                                .entry(body.file)
                                .or_default()
                                .push((body.id, step.span.start_byte));
                        }
                        // A free destination is a global for a binding write.
                        // A member write reads its base first, so that same
                        // free name can also appear as an unresolved root.
                        if let Some((id, Some(_))) = assigned_place_and_value(step)
                            && let Some(place) = place_by_id(db, id)
                        {
                            if !place.projections.is_empty() {
                                property_writes
                                    .entry(body.file)
                                    .or_default()
                                    .push((body.id, step.span.start_byte));
                            }
                            if let PlaceRoot::Global { name, .. }
                            | PlaceRoot::Unknown { evidence: name } = &place.root
                            {
                                free_writes
                                    .entry(body.file)
                                    .or_default()
                                    .entry(name)
                                    .or_default()
                                    .push(step.span.start_byte);
                            }
                        }
                        if let Some((
                            _,
                            Some(MirValue::Closure {
                                captures: places, ..
                            }),
                        )) = assigned_place_and_value(step)
                        {
                            captures.entry(body.id).or_default().extend(places);
                        }
                    }
                } else {
                    steps.sort_by_key(|operation| (operation.ordinal, operation.id));
                }
            }
        }

        for writes in property_writes.values_mut() {
            writes.sort_unstable_by_key(|&(_, offset)| offset);
        }
        let mut successors = BTreeMap::<BasicBlockId, Vec<_>>::new();
        let mut condition_edges = BTreeMap::<BasicBlockId, Vec<(CfgEdgeKind, BasicBlockId)>>::new();
        let mut suspensions = BTreeMap::<_, Vec<_>>::new();
        for edge in db.cfg_edges() {
            if matches!(
                edge.kind,
                CfgEdgeKind::AwaitSuspend | CfgEdgeKind::YieldSuspend
            ) {
                suspensions
                    .entry(edge.cfg_function)
                    .or_default()
                    .push((edge.from_block, edge.to_block));
            }
            if edge.view != CfgView::NormalControl {
                continue;
            }
            successors
                .entry(edge.from_block)
                .or_default()
                .push((edge.to_block, edge.kind));
            if matches!(edge.kind, CfgEdgeKind::True | CfgEdgeKind::False) {
                condition_edges
                    .entry(edge.from_block)
                    .or_default()
                    .push((edge.kind, edge.to_block));
            }
        }

        let mut eval_sites = BTreeMap::<_, Vec<_>>::new();
        for row in db.unsupported_semantics() {
            if row.language.is_ts_family()
                && row.construct == "eval"
                && let Some(body) = row.body
            {
                eval_sites
                    .entry(row.file)
                    .or_default()
                    .push((body, row.span.start_byte));
            }
        }

        Self {
            eval_sites,
            operations,
            captures,
            free_writes,
            property_writes,
            ts_spans,
            blocks: cfg_blocks_by_operation(db),
            unknown_writes: db
                .unsupported_semantics()
                .iter()
                .filter(|row| {
                    row.language.is_ts_family()
                        && row.affected_places.is_empty()
                        && row.conservative_action == ConservativeAction::HavocAffectedPlaces
                })
                .filter_map(|row| Some((row.body?, row.operation?)))
                .collect(),
            suspensions: db
                .cfg_functions()
                .iter()
                .filter_map(|cfg| Some((cfg.body, suspensions.remove(&cfg.id)?)))
                .collect(),
            successors,
            condition_edges,
        }
    }

    /// Nested assignments and calls can change a property through an
    /// alias. Implicit invocation need not appear in the outer MIR.
    fn has_nested_property_write(&self, body: MirBodyId) -> bool {
        let span = self.ts_spans[&body];
        self.property_writes.get(&span.file).is_some_and(|writes| {
            let start = writes.partition_point(|&(_, offset)| offset < span.start_byte);
            writes[start..]
                .iter()
                .take_while(|&&(_, offset)| offset < span.end_byte)
                .any(|&(owner, _)| owner != body)
        })
    }

    fn has_nonlocal_write(&self, body: MirBodyId, root: &PlaceRoot) -> bool {
        let Some(span) = self.ts_spans.get(&body) else {
            return false;
        };
        if self.eval_sites.get(&span.file).is_some_and(|sites| {
            sites.iter().any(|&(owner, offset)| {
                // A sibling closure can evaluate code in the same
                // enclosing environment as a free reference.
                owner != body
                    && (matches!(root, PlaceRoot::Global { .. } | PlaceRoot::Unknown { .. })
                        || (span.start_byte..span.end_byte).contains(&offset))
            })
        }) {
            return true;
        }
        let Some(writes) = self.free_writes.get(&span.file) else {
            return false;
        };
        match root {
            PlaceRoot::Local { name, .. }
            | PlaceRoot::ScopedLocal { name, .. }
            | PlaceRoot::Parameter {
                name: Some(name), ..
            } => writes.get(name.as_str()).is_some_and(|offsets| {
                offsets
                    .iter()
                    .any(|offset| (span.start_byte..span.end_byte).contains(offset))
            }),
            PlaceRoot::Global { name, .. } | PlaceRoot::Unknown { evidence: name } => {
                writes.contains_key(name.as_str())
            }
            // For an unnamed temporary, conservatively retain nested writes.
            PlaceRoot::Temporary { .. } => writes
                .values()
                .flatten()
                .any(|offset| (span.start_byte..span.end_byte).contains(offset)),
            _ => false,
        }
    }

    /// The successor a nil-testing branch takes when the tested place is not nil.
    ///
    /// `nil_on_true` names the edge on which the place *is* nil, so the error
    /// edge is the opposite sense.
    fn error_edge_target(
        &self,
        branch_block: BasicBlockId,
        nil_test: BranchNilTest,
    ) -> Option<BasicBlockId> {
        let error_kind = if nil_test.nil_on_true() {
            CfgEdgeKind::False
        } else {
            CfgEdgeKind::True
        };
        self.condition_edges
            .get(&branch_block)?
            .iter()
            .find(|(kind, _)| *kind == error_kind)
            .map(|(_, target)| *target)
    }

    fn may_intervene(
        &self,
        operations: &[&MirOperation],
        start: usize,
        position: usize,
        end: usize,
    ) -> bool {
        let block_at = |i: usize| {
            let op = operations[i];
            self.blocks.get(&(op.body, op.id)).copied()
        };
        let (Some(from), Some(block), Some(to)) =
            (block_at(start), block_at(position), block_at(end))
        else {
            return true;
        };
        !(block == from && position < start
            || block == to && position > end
            || matches!(self.reaches(from, block), BlockReach::DoesNotReach)
            || matches!(self.reaches(block, to), BlockReach::DoesNotReach))
    }

    fn reaches(&self, start: BasicBlockId, target: BasicBlockId) -> BlockReach {
        self.search(start, target, true)
    }

    fn search(
        &self,
        start: BasicBlockId,
        target: BasicBlockId,
        include_cleanup: bool,
    ) -> BlockReach {
        if start == target {
            return BlockReach::Reaches;
        }
        let mut seen = BTreeSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(current) = queue.pop_front() {
            for &(destination, kind) in self.successors.get(&current).into_iter().flatten() {
                if !include_cleanup && kind == CfgEdgeKind::Cleanup {
                    continue;
                }
                if destination == target {
                    return BlockReach::Reaches;
                }
                if seen.len() >= MAX_ERROR_PATH_BLOCKS {
                    return BlockReach::BudgetExceeded;
                }
                if seen.insert(destination) {
                    queue.push_back(destination);
                }
            }
        }
        BlockReach::DoesNotReach
    }
}

fn guard_outcome_result(
    db: &AnalysisDb,
    event: &ControlCallEvent,
    query: &GuardQuery,
    query_digest: &str,
    verdict: GuardVerdict,
) -> PolicyResult {
    let mut evidence = vec![
        ("policy", "guard_outcome".to_string()),
        ("outcome", guard_outcome_label(verdict.outcome).to_string()),
        ("reason", verdict.reason.to_string()),
        ("required_guard", query.guard.values().join(",")),
        ("dominance_evidence", verdict.dominance.to_string()),
        ("identity_binding", verdict.identity.to_string()),
        (
            "require_checked_error",
            query.require_checked_error.to_string(),
        ),
        ("requested_max_depth", query.max_depth.to_string()),
    ];
    if let Some(budget) = verdict.budget {
        evidence.push(("budget", budget.to_string()));
    }

    let mut violation = control_violation(
        db,
        event,
        PolicyOperation::ControlFlowGuardOutcomes,
        query_digest,
        evidence,
    );
    match verdict.outcome {
        PolicyOutcome::Unknown | PolicyOutcome::NotAnalyzed => {
            violation.set_status(if verdict.budget.is_some() {
                PolicyStatus::BudgetExceeded
            } else {
                PolicyStatus::Unknown
            });
            violation.set_precision(PolicyPrecision::Unknown);
        }
        PolicyOutcome::Covered | PolicyOutcome::Violation => {}
    }
    PolicyResult::new(verdict.outcome, violation)
}

fn guard_outcome_label(outcome: PolicyOutcome) -> &'static str {
    match outcome {
        PolicyOutcome::Covered => "covered",
        PolicyOutcome::Violation => "violation",
        PolicyOutcome::Unknown => "unknown",
        PolicyOutcome::NotAnalyzed => "not_analyzed",
    }
}

fn missing_cleanup_calls(
    db: &AnalysisDb,
    query: &LifecycleQuery,
    query_digest: &str,
) -> Vec<PolicyViolation> {
    if query.max_depth == 0
        || query.max_paths == 0
        || query.start.kind() != EventPatternKind::Call
        || query.cleanup.kind() != EventPatternKind::Call
    {
        return Vec::new();
    }

    let events = ordered_control_call_events(
        db,
        query.minimum_precision,
        ControlProof::Cleanup(&query.cleanup),
    );
    let by_function = control_events_by_function(&events);
    let starts = events
        .iter()
        .filter(|event| event_matches_pattern(event, &query.start))
        .map(|event| event.body)
        .collect::<BTreeSet<_>>();
    if starts.is_empty() {
        return Vec::new();
    }
    let postdominators = BlockRelation::postdominators(db, &starts);
    let mut results = Vec::new();
    let mut truncated = false;

    'functions: for function_events in by_function.values() {
        for site in function_events.chunk_by(|a, b| a.site == b.site) {
            let Some(protected) = ProtectedSite::matching(site, &query.start) else {
                continue;
            };
            let event = protected.event;
            observe_events(1);
            let coverage = relation_coverage(
                function_events.iter().filter(|candidate| {
                    !candidate.scheduled
                        && candidate.site != event.site
                        && event_matches_pattern(candidate, &query.cleanup)
                        && (candidate.order > event.order
                            || postdominators.proves_block_order(candidate, event))
                }),
                event,
                &postdominators,
            );
            let (event, coverage) = protected.coverage(coverage);
            match coverage {
                RelationCoverage::Established => continue,
                RelationCoverage::NotEstablished(_) if !query.report_unknown_coverage => continue,
                RelationCoverage::NotEstablished(_) | RelationCoverage::Refuted { .. } => {}
            }
            if results.len() >= query.max_paths {
                truncated = true;
                break 'functions;
            }
            match coverage {
                RelationCoverage::NotEstablished(reason) => results.push(unknown_control_result(
                    db,
                    event,
                    PolicyOperation::ControlFlowMissingCleanup,
                    query_digest,
                    vec![
                        ("policy", "missing_cleanup".to_string()),
                        ("required_cleanup", query.cleanup.values().join(",")),
                        ("dominance_evidence", reason.to_string()),
                        (
                            "require_error_cleanup",
                            query.require_error_cleanup.to_string(),
                        ),
                        ("requested_max_depth", query.max_depth.to_string()),
                    ],
                )),
                _ => results.push(
                    control_violation(
                        db,
                        event,
                        PolicyOperation::ControlFlowMissingCleanup,
                        query_digest,
                        vec![
                            ("policy", "missing_cleanup".to_string()),
                            ("required_cleanup", query.cleanup.values().join(",")),
                            ("uncovered_path", format!("{} -> exit", event.target_label)),
                            (
                                "dominance_evidence",
                                coverage
                                    .refuted_evidence(DOMINANCE_NO_CLEANUP_CANDIDATE)
                                    .to_string(),
                            ),
                            (
                                "require_error_cleanup",
                                query.require_error_cleanup.to_string(),
                            ),
                            ("requested_max_depth", query.max_depth.to_string()),
                        ],
                    )
                    .with_path_evidence(
                        [event.target_label.clone(), "exit".to_string()],
                        PolicyEvidenceEdgeKind::Control,
                    ),
                ),
            }
        }
    }

    if truncated && let Some(last) = results.pop() {
        results.push(last.with_budget_exceeded("control_flow_query_budget"));
    }

    results
}

/// Whether one CFG block relation covered an event, across every candidate.
///
/// `Established` is the only answer that proves coverage. `NotEstablished`
/// carries the first reason a lookup could not be evaluated, and `Refuted`
/// means every candidate was evaluated and none covered the event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelationCoverage {
    Established,
    NotEstablished(&'static str),
    Refuted { saw_candidate: bool },
}

impl RelationCoverage {
    /// Evidence value naming what decided a refuted result.
    fn refuted_evidence(self, without_candidate: &'static str) -> &'static str {
        match self {
            Self::Refuted {
                saw_candidate: true,
            } => DOMINANCE_FROM_RELATION,
            _ => without_candidate,
        }
    }
}

/// Folds every candidate's relation answer into one coverage verdict.
///
/// A single `Holds` proves coverage; otherwise the first `Unknown` reason wins
/// over refutation, because an unevaluated lookup is not a refutation.
fn relation_coverage<'a>(
    candidates: impl Iterator<Item = &'a &'a ControlCallEvent>,
    event: &ControlCallEvent,
    relation: &BlockRelation,
) -> RelationCoverage {
    if event.scheduled {
        return RelationCoverage::NotEstablished(SCHEDULED_CALLBACK);
    }
    let mut unknown_reason = None;
    let mut saw_candidate = false;
    for candidate in candidates {
        saw_candidate = true;
        match relation.answer(candidate, event) {
            DominanceAnswer::Holds => return RelationCoverage::Established,
            DominanceAnswer::DoesNotHold => {}
            DominanceAnswer::Unknown(reason) => {
                unknown_reason.get_or_insert(reason);
            }
        }
    }
    match unknown_reason {
        Some(reason) => RelationCoverage::NotEstablished(reason),
        None => RelationCoverage::Refuted { saw_candidate },
    }
}

/// Reason a CFG block relation could not answer a lookup.
///
/// One of the two events carried no basic block, so the relation has nothing to
/// look up.
pub(crate) const DOMINANCE_MISSING_BLOCK_IDS: &str = "missing_block_ids";
/// Reason a CFG block relation could not answer a lookup: the relation itself
/// has no rows, so the analysis never established it for this run.
pub(crate) const DOMINANCE_EMPTY_RELATION: &str = "empty_relation";
/// Evidence value naming the relation that decided an emitted control result.
const DOMINANCE_FROM_RELATION: &str = "dominator_relation";
/// Evidence value for a control result decided without any candidate to relate.
const DOMINANCE_NO_CANDIDATE: &str = "no_guard_candidate";
/// Evidence value for a lifecycle result decided without any cleanup candidate.
const DOMINANCE_NO_CLEANUP_CANDIDATE: &str = "no_cleanup_candidate";

/// Three-valued answer from one CFG block relation lookup.
///
/// The relation is only a proof when it answers [`DominanceAnswer::Holds`].
/// Missing inputs answer [`DominanceAnswer::Unknown`] with the reason, so a
/// caller can report "not established" instead of reading absence as coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DominanceAnswer {
    Holds,
    DoesNotHold,
    Unknown(&'static str),
}

/// A transform chooses one evaluation order throughout a function. The
/// union CFG is conservative, but can switch orders midway through a tag.
/// Only index functions with a choice or a queried cleanup obligation.
#[derive(Default)]
struct EvaluationOrders {
    paths: BTreeMap<BasicBlockId, Vec<(BasicBlockId, CfgEdgeKind)>>,
    boundaries: BTreeSet<BasicBlockId>,
    normal_returns: BTreeMap<BasicBlockId, BasicBlockId>,
}

impl EvaluationOrders {
    fn new(db: &AnalysisDb, starts: Option<&BTreeSet<MirBodyId>>) -> Self {
        let reverse = starts.is_some();
        let functions = if let Some(starts) = starts {
            db.cfg_functions()
                .iter()
                .filter(|cfg| cfg.language.is_ts_family() && starts.contains(&cfg.body))
                .map(|cfg| cfg.id)
                .collect::<BTreeSet<_>>()
        } else {
            db.cfg_edges()
                .iter()
                .filter(|edge| {
                    matches!(edge.kind, CfgEdgeKind::DeferredOrder | CfgEdgeKind::Finally)
                })
                .map(|edge| edge.cfg_function)
                .collect()
        };
        let mut orders = Self::default();
        if functions.is_empty() {
            return orders;
        }
        // Walk from the event toward entry for guards, toward exits for cleanup.
        for edge in db.cfg_edges() {
            if edge.view != CfgView::NormalControl
                || edge.from_block == edge.to_block
                || !functions.contains(&edge.cfg_function)
            {
                continue;
            }
            let (from, to) = if reverse {
                (edge.from_block, edge.to_block)
            } else {
                (edge.to_block, edge.from_block)
            };
            orders.paths.entry(from).or_default().push((to, edge.kind));
        }
        for block in db.cfg_blocks() {
            if !functions.contains(&block.cfg_function) {
                continue;
            }
            let boundary = if reverse {
                matches!(
                    block.kind,
                    BasicBlockKind::ExitNormal | BasicBlockKind::ExitExceptional
                ) || !orders.paths.contains_key(&block.id)
            } else {
                block.kind == BasicBlockKind::Entry
            };
            if boundary {
                orders.boundaries.insert(block.id);
            }
        }
        if reverse {
            // A start that throws out of its function never returns a resource.
            // Check from its normal continuation. An intervening call can
            // still exit exceptionally, and local handlers remain observable.
            let exits = exceptional_exits(db);
            for (&block, paths) in &orders.paths {
                if paths
                    .iter()
                    .any(|(to, kind)| *kind == CfgEdgeKind::ImplicitThrow && exits.contains(to))
                    && let Some(&(normal, _)) =
                        paths.iter().find(|(_, kind)| *kind == CfgEdgeKind::Normal)
                {
                    orders.normal_returns.insert(block, normal);
                }
            }
        }
        orders
    }

    fn requires(&self, candidate: BasicBlockId, event: BasicBlockId) -> bool {
        if !self.paths.contains_key(&event) {
            return false;
        }
        [CfgEdgeKind::SourceOrder, CfgEdgeKind::DeferredOrder]
            .into_iter()
            .all(|excluded| {
                let mut seen = BTreeSet::new();
                let mut pending = vec![event];
                while let Some(block) = pending.pop() {
                    if !seen.insert(block) || block == candidate {
                        continue;
                    }
                    if self.boundaries.contains(&block) {
                        return false;
                    }
                    for &(next, kind) in self.paths.get(&block).into_iter().flatten() {
                        if kind != excluded {
                            pending.push(next);
                        }
                    }
                }
                seen.contains(&candidate)
            })
    }

    /// A shared finalizer can resume the wrong completion, and an
    /// intervening call may always return. If every bypass depends on
    /// one of those possibilities, the graph cannot prove a violation.
    fn uncertain_bypass(
        &self,
        candidate: BasicBlockId,
        event: BasicBlockId,
    ) -> Option<&'static str> {
        if !self.paths.contains_key(&event) {
            return None;
        }
        let mut pending = vec![event];
        let mut seen = BTreeSet::new();
        let mut reason = None;
        while let Some(block) = pending.pop() {
            if block == candidate || !seen.insert(block) {
                continue;
            }
            if self.boundaries.contains(&block) {
                return None;
            }
            for &(next, kind) in self.paths.get(&block).into_iter().flatten() {
                if kind == CfgEdgeKind::Cleanup {
                    reason = Some("shared_finally_completion");
                } else if kind == CfgEdgeKind::ImplicitThrow
                    && self.normal_returns.contains_key(&block)
                {
                    reason = Some("possible_call_exception");
                } else {
                    pending.push(next);
                }
            }
        }
        reason
    }
}

/// Adjacency over one CFG block relation, built once per query.
struct BlockRelation {
    by_source: BTreeMap<BasicBlockId, Vec<BasicBlockId>>,
    orders: EvaluationOrders,
}

impl BlockRelation {
    fn new(
        edges: impl IntoIterator<Item = (BasicBlockId, BasicBlockId)>,
        orders: EvaluationOrders,
    ) -> Self {
        let mut by_source = BTreeMap::<BasicBlockId, Vec<BasicBlockId>>::new();
        for (source, destination) in edges {
            by_source.entry(source).or_default().push(destination);
        }
        Self { by_source, orders }
    }

    fn dominators(db: &AnalysisDb) -> Self {
        Self::new(
            db.cfg_dominators()
                .iter()
                .map(|fact| (fact.dominated, fact.dominator)),
            EvaluationOrders::new(db, None),
        )
    }

    fn postdominators(db: &AnalysisDb, starts: &BTreeSet<MirBodyId>) -> Self {
        Self::new(
            db.cfg_postdominators()
                .iter()
                .map(|fact| (fact.postdominated, fact.postdominator)),
            EvaluationOrders::new(db, Some(starts)),
        )
    }

    /// Switch tests and transformed decorators can execute in a different
    /// order from the MIR list. Only a proven relation between distinct
    /// blocks can override the operation order within the list.
    fn proves_block_order(&self, candidate: &ControlCallEvent, event: &ControlCallEvent) -> bool {
        matches!((candidate.block, event.block), (Some(a), Some(b))
            if a != b && matches!(self.answer_for_blocks(a,b), DominanceAnswer::Holds))
    }

    fn answer(&self, candidate: &ControlCallEvent, event: &ControlCallEvent) -> DominanceAnswer {
        let (Some(source), Some(target)) = (candidate.block, event.block) else {
            return DominanceAnswer::Unknown(DOMINANCE_MISSING_BLOCK_IDS);
        };
        // A path that skips this site refutes dominance regardless of the
        // target. Only a positive proof depends on which callee ran.
        match self.answer_for_blocks(source, target) {
            DominanceAnswer::Holds if candidate.alternative => {
                DominanceAnswer::Unknown(ALTERNATIVE_TARGET)
            }
            answer => answer,
        }
    }

    fn answer_for_blocks(&self, candidate: BasicBlockId, event: BasicBlockId) -> DominanceAnswer {
        let event = self
            .orders
            .normal_returns
            .get(&event)
            .copied()
            .unwrap_or(event);
        if candidate == event {
            return DominanceAnswer::Holds;
        }
        if self.by_source.is_empty() {
            return DominanceAnswer::Unknown(DOMINANCE_EMPTY_RELATION);
        }
        if self.reaches(event, candidate) || self.orders.requires(candidate, event) {
            DominanceAnswer::Holds
        } else if let Some(reason) = self.orders.uncertain_bypass(candidate, event) {
            DominanceAnswer::Unknown(reason)
        } else {
            DominanceAnswer::DoesNotHold
        }
    }

    fn reaches(&self, start: BasicBlockId, target: BasicBlockId) -> bool {
        let mut seen = BTreeSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(current) = queue.pop_front() {
            for destination in self.by_source.get(&current).into_iter().flatten().copied() {
                if destination == target {
                    return true;
                }
                if seen.insert(destination) {
                    queue.push_back(destination);
                }
            }
        }
        false
    }
}

#[derive(Debug, Clone)]
struct FlowSource {
    node: DataFlowNodeId,
    label: String,
    precision: PolicyPrecision,
    heuristic: bool,
}

#[derive(Debug, Clone)]
struct FlowSink {
    node: DataFlowNodeId,
    site: CallSiteId,
    file: String,
    range: crate::diagnostics::TextRange,
    target_label: String,
    precision: PolicyPrecision,
    heuristic: bool,
}

fn matching_flow_sources(
    db: &AnalysisDb,
    store: &DataFlowStore,
    pattern: &SourcePattern,
) -> Vec<FlowSource> {
    let mut sources = BTreeMap::<DataFlowNodeId, FlowSource>::new();
    match pattern.kind() {
        SourcePatternKind::HttpRequest => {
            for node in store
                .nodes()
                .iter()
                .filter(|node| node.kind == DataFlowNodeKind::Source)
            {
                let Some(model) = node
                    .model
                    .and_then(|model| store.models().iter().find(|fact| fact.id == model))
                else {
                    continue;
                };
                if model
                    .payload_labels
                    .iter()
                    .any(|label| http_source_label(label))
                {
                    sources.insert(
                        node.id,
                        FlowSource {
                            node: node.id,
                            label: model
                                .model_id
                                .clone()
                                .unwrap_or_else(|| "http_request".to_string()),
                            precision: policy_precision_from_data_flow(model.precision),
                            heuristic: true,
                        },
                    );
                }
            }
        }
        SourcePatternKind::SecretLike => {
            for node in store.nodes() {
                if node.kind == DataFlowNodeKind::Source
                    && source_model_matches_values(store, node, pattern.values())
                {
                    sources.insert(
                        node.id,
                        FlowSource {
                            node: node.id,
                            label: source_node_label(store, node),
                            precision: PolicyPrecision::Heuristic,
                            heuristic: true,
                        },
                    );
                }

                if node.kind == DataFlowNodeKind::Place
                    && let Some(place) = node.place.and_then(|place| place_by_id(db, place))
                    && place_matches_values(place, pattern.values())
                {
                    sources.insert(
                        node.id,
                        FlowSource {
                            node: node.id,
                            label: place_label(place),
                            precision: PolicyPrecision::Heuristic,
                            heuristic: true,
                        },
                    );
                }
            }
        }
    }
    sources.into_values().collect()
}

fn matching_flow_sinks(
    db: &AnalysisDb,
    store: &DataFlowStore,
    pattern: &SinkPattern,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
) -> Vec<FlowSink> {
    let mut sinks = BTreeMap::<(CallSiteId, DataFlowNodeId), FlowSink>::new();

    for edge in db.refined_call_edges() {
        if edge.has_remapped_arguments() {
            continue;
        }
        let Some(site) = site_by_id.get(&edge.site).copied() else {
            continue;
        };
        if !sink_matches_edge(db, pattern, edge, site_by_id) {
            continue;
        }
        push_flow_sinks_for_site(
            db,
            store,
            pattern,
            site,
            best_call_target_label(db, edge, site_by_id),
            policy_precision_from_call_precision(edge.precision),
            &mut sinks,
        );
    }

    sinks.into_values().collect()
}

fn push_flow_sinks_for_site(
    db: &AnalysisDb,
    store: &DataFlowStore,
    pattern: &SinkPattern,
    site: &CallSiteFact,
    target_label: String,
    precision: PolicyPrecision,
    sinks: &mut BTreeMap<(CallSiteId, DataFlowNodeId), FlowSink>,
) {
    let sink_precision = match pattern.kind() {
        SinkPatternKind::Call => precision,
        SinkPatternKind::Logger => PolicyPrecision::Heuristic,
    };
    let sink_heuristic = pattern.kind() == SinkPatternKind::Logger;

    for place in sink_places_for_site(pattern, site) {
        for node in nodes_for_place(store, place) {
            sinks.insert(
                (site.id, node.id),
                FlowSink {
                    node: node.id,
                    site: site.id,
                    file: db.path_for(site.file),
                    range: site.span.diagnostic_range(),
                    target_label: target_label.clone(),
                    precision: sink_precision,
                    heuristic: sink_heuristic,
                },
            );
        }
    }
}

/// Places a sink pattern watches at one call site.
///
/// A positional pattern names exactly one source-order argument and never the
/// receiver; an unpositioned one watches every argument plus the receiver.
fn sink_places_for_site(pattern: &SinkPattern, site: &CallSiteFact) -> Vec<PlaceId> {
    match pattern.argument_position() {
        Some(position) => site.arguments.get(position).copied().into_iter().collect(),
        None => site
            .arguments
            .iter()
            .copied()
            .chain(site.receiver)
            .collect(),
    }
}

fn nodes_for_place(store: &DataFlowStore, place: PlaceId) -> Vec<&DataFlowNodeFact> {
    store
        .nodes()
        .iter()
        .filter(|node| node.place == Some(place))
        .collect()
}

fn sink_matches_edge(
    db: &AnalysisDb,
    pattern: &SinkPattern,
    edge: &RefinedCallEdgeFact,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
) -> bool {
    let candidates = call_edge_match_candidates(db, edge, site_by_id);
    match pattern.kind() {
        SinkPatternKind::Call => explicit_values_match_preferred(
            pattern.values(),
            &candidates.semantic,
            &candidates.syntax,
        ),
        SinkPatternKind::Logger => candidates
            .all()
            .any(|candidate| logger_candidate(candidate)),
    }
}

fn function_call_match<'a>(function: &'a FunctionFact, pattern: &EventPattern) -> Option<&'a str> {
    if pattern.kind() != EventPatternKind::Call {
        return None;
    }

    function
        .calls
        .iter()
        .find(|candidate| {
            pattern
                .values()
                .iter()
                .any(|value| call_name_matches(candidate, value))
        })
        .map(String::as_str)
}

fn call_name_matches(candidate: &str, value: &str) -> bool {
    candidate == value
        || candidate
            .rsplit_once('.')
            .is_some_and(|(_, tail)| tail == value)
}

fn matching_sanitizer_sites(
    db: &AnalysisDb,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
    barrier: &BarrierPattern,
) -> BTreeSet<CallSiteId> {
    match barrier.kind() {
        BarrierPatternKind::None => BTreeSet::new(),
        BarrierPatternKind::CallAny => db
            .call_sites()
            .iter()
            .map(|site| site.id)
            .filter(|site| barrier_matches_call_site(db, site_by_id, *site, barrier))
            .collect(),
    }
}

fn barrier_matches_call_site(
    db: &AnalysisDb,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
    site: CallSiteId,
    barrier: &BarrierPattern,
) -> bool {
    if barrier.kind() != BarrierPatternKind::CallAny {
        return false;
    }
    let mut semantic = Vec::new();
    let mut syntax = Vec::new();
    for edge in db
        .refined_call_edges()
        .iter()
        .filter(|edge| edge.site == site && !edge.has_remapped_arguments())
    {
        let candidates = call_edge_match_candidates(db, edge, site_by_id);
        // The barrier kills every transfer for the site, so matching just
        // one branch of a JavaScript function value is insufficient.
        // A possible direct argument is enough for a sink, but cannot
        // prove a barrier when a wrapper may supply different arguments.
        if edge.language.is_ts_family()
            && (edge.may_remap_arguments()
                || edge.status != CallTargetStatus::Resolved
                || !explicit_values_match_preferred(
                    barrier.values(),
                    &candidates.semantic,
                    &candidates.syntax,
                ))
        {
            return false;
        }
        semantic.extend(candidates.semantic);
        syntax.extend(candidates.syntax);
    }
    if let Some(site) = site_by_id.get(&site) {
        syntax.push(call_site_label(site));
    }
    semantic.sort();
    semantic.dedup();
    syntax.sort();
    syntax.dedup();
    explicit_values_match_preferred(barrier.values(), &semantic, &syntax)
}

fn flow_violation(
    _db: &AnalysisDb,
    store: &DataFlowStore,
    source: &FlowSource,
    sink: &FlowSink,
    path: &DataFlowPath,
    query: &FlowQuery,
    query_digest: &str,
) -> PolicyViolation {
    let (status, precision) = match path.status {
        DataFlowPathStatus::Found => {
            let path_precision = path_precision(store, path).unwrap_or(source.precision);
            let precision =
                min_policy_precision([source.precision, sink.precision, path_precision]);
            let status = found_data_flow_status(source, sink, precision);
            (status, precision)
        }
        DataFlowPathStatus::Unknown => (PolicyStatus::Unknown, PolicyPrecision::Unknown),
        DataFlowPathStatus::BudgetExceeded => {
            (PolicyStatus::BudgetExceeded, PolicyPrecision::Unknown)
        }
        DataFlowPathStatus::NotFound => (PolicyStatus::Unknown, PolicyPrecision::Unknown),
    };

    let barrier_status = match query.barriers.kind() {
        BarrierPatternKind::None => "not_configured",
        BarrierPatternKind::CallAny => "uncovered",
    };
    let mut evidence = vec![
        ("policy".to_string(), "forbidden_flow".to_string()),
        ("source".to_string(), source.label.clone()),
        ("sink".to_string(), sink.target_label.clone()),
        ("sink_call_site".to_string(), sink.site.0.to_string()),
        (
            "path_status".to_string(),
            data_flow_path_status_label(path.status).to_string(),
        ),
        ("path".to_string(), path_label(store, path)),
        ("path_edge_count".to_string(), path.edges.len().to_string()),
        ("barrier_status".to_string(), barrier_status.to_string()),
        (
            "supported_scope".to_string(),
            "bounded_private_data_flow".to_string(),
        ),
        (
            "requested_max_depth".to_string(),
            query.max_depth.to_string(),
        ),
        (
            "requested_max_paths".to_string(),
            query.max_paths.to_string(),
        ),
        (
            "minimum_precision".to_string(),
            policy_precision_label(query.minimum_precision).to_string(),
        ),
    ];
    if query.barriers.kind() == BarrierPatternKind::CallAny {
        evidence.push((
            "required_barrier".to_string(),
            query.barriers.values().join(","),
        ));
    }
    if let Some(reason) = path.budget_reason {
        evidence.push(("budget_reason".to_string(), format!("{reason:?}")));
    }
    if let Some(confidence) = path_confidence(store, path) {
        evidence.push((
            "data_flow_confidence".to_string(),
            data_flow_confidence_label(confidence).to_string(),
        ));
    }

    let mut hops = vec![source.label.clone()];
    for edge in path_edges(store, path) {
        hops.push(data_flow_edge_step_label(edge.kind).to_string());
    }
    hops.push(sink.target_label.clone());

    PolicyViolation::new(
        PolicyOperation::DataFlowForbidden,
        query_digest,
        sink.file.clone(),
        sink.range,
        status,
        precision,
        evidence,
    )
    .with_path_evidence(hops, PolicyEvidenceEdgeKind::DataTaint)
}

fn found_data_flow_status(
    source: &FlowSource,
    sink: &FlowSink,
    precision: PolicyPrecision,
) -> PolicyStatus {
    if source.heuristic
        || sink.heuristic
        || !matches!(
            precision,
            PolicyPrecision::Exact | PolicyPrecision::SetupAware
        )
    {
        PolicyStatus::Heuristic
    } else {
        PolicyStatus::Exact
    }
}

fn flow_result_key(source: &FlowSource, sink: &FlowSink, path: &DataFlowPath) -> String {
    format!(
        "{}:{}:{}:{}:{:?}:{:?}",
        source.node.0, sink.site.0, sink.node.0, sink.target_label, path.status, path.edges
    )
}

fn push_capped_data_flow_violation(
    results: &mut Vec<PolicyViolation>,
    violation: PolicyViolation,
    max_paths: usize,
) -> bool {
    if results.len() < max_paths {
        results.push(violation);
        true
    } else {
        if let Some(last) = results.pop() {
            results.push(last.with_budget_exceeded("data_flow_query_budget"));
        }
        false
    }
}

fn data_flow_violation_meets_minimum(
    violation: &PolicyViolation,
    minimum: PolicyPrecision,
) -> bool {
    if matches!(
        violation.status(),
        PolicyStatus::Unknown | PolicyStatus::BudgetExceeded | PolicyStatus::Unsupported
    ) {
        return true;
    }
    precision_rank(violation.precision()) >= precision_rank(minimum)
}

fn path_precision(store: &DataFlowStore, path: &DataFlowPath) -> Option<PolicyPrecision> {
    let mut precision = None;
    for edge in path_edges(store, path) {
        precision = Some(match precision {
            Some(current) => {
                min_policy_precision([current, policy_precision_from_data_flow(edge.precision)])
            }
            None => policy_precision_from_data_flow(edge.precision),
        });
    }
    precision
}

fn path_confidence(store: &DataFlowStore, path: &DataFlowPath) -> Option<DataFlowConfidence> {
    let mut confidence = None;
    for edge in path_edges(store, path) {
        confidence = Some(match confidence {
            Some(current) => min_data_flow_confidence(current, edge.confidence),
            None => edge.confidence,
        });
    }
    confidence
}

fn path_edges<'a>(store: &'a DataFlowStore, path: &DataFlowPath) -> Vec<&'a DataFlowEdgeFact> {
    path.edges
        .iter()
        .filter_map(|id| store.edges().iter().find(|edge| edge.id == *id))
        .collect()
}

fn path_label(store: &DataFlowStore, path: &DataFlowPath) -> String {
    if path.edges.is_empty() {
        return data_flow_path_status_label(path.status).to_string();
    }
    path_edges(store, path)
        .into_iter()
        .map(|edge| data_flow_edge_step_label(edge.kind))
        .collect::<Vec<_>>()
        .join(" -> ")
}

fn min_policy_precision<const N: usize>(values: [PolicyPrecision; N]) -> PolicyPrecision {
    values
        .into_iter()
        .min_by_key(|precision| precision_rank(*precision))
        .unwrap_or(PolicyPrecision::Unknown)
}

fn min_data_flow_confidence(
    left: DataFlowConfidence,
    right: DataFlowConfidence,
) -> DataFlowConfidence {
    if data_flow_confidence_rank(left) <= data_flow_confidence_rank(right) {
        left
    } else {
        right
    }
}

fn source_model_matches_values(
    store: &DataFlowStore,
    node: &DataFlowNodeFact,
    values: &[String],
) -> bool {
    node.model
        .and_then(|model| store.models().iter().find(|fact| fact.id == model))
        .is_some_and(|model| {
            model
                .payload_labels
                .iter()
                .chain(model.model_id.iter())
                .any(|label| contains_any_folded(label, values))
        })
}

fn source_node_label(store: &DataFlowStore, node: &DataFlowNodeFact) -> String {
    node.model
        .and_then(|model| store.models().iter().find(|fact| fact.id == model))
        .and_then(|model| model.model_id.clone())
        .unwrap_or_else(|| "source".to_string())
}

fn place_by_id(db: &AnalysisDb, place: PlaceId) -> Option<&PlaceFact> {
    db.mir_place(place)
}

fn place_matches_values(place: &PlaceFact, values: &[String]) -> bool {
    place_name_values(place)
        .iter()
        .any(|candidate| contains_any_folded(candidate, values))
}

fn place_label(place: &PlaceFact) -> String {
    place_name_values(place)
        .into_iter()
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "place".to_string())
}

fn place_name_values(place: &PlaceFact) -> Vec<String> {
    let mut values = Vec::new();
    match &place.root {
        PlaceRoot::Local { name, .. }
        | PlaceRoot::ScopedLocal { name, .. }
        | PlaceRoot::Global { name, .. } => {
            values.push(name.clone());
        }
        PlaceRoot::Parameter { name, index, .. } => {
            values.push(name.clone().unwrap_or_else(|| format!("param{index}")));
        }
        PlaceRoot::Temporary { ordinal, .. } => values.push(format!("temporary{ordinal}")),
        PlaceRoot::CallReturn { call } => values.push(format!("call_return{}", call.0)),
        PlaceRoot::Unknown { evidence } => values.push(evidence.clone()),
    }
    for projection in &place.projections {
        match projection {
            PlaceProjection::Field(value)
            | PlaceProjection::Property(value)
            | PlaceProjection::IndexKnown(value) => values.push(value.clone()),
            PlaceProjection::IndexUnknown { evidence } | PlaceProjection::Unknown { evidence } => {
                values.push(evidence.clone());
            }
            PlaceProjection::Deref => values.push("deref".to_string()),
            PlaceProjection::AwaitResult => values.push("await".to_string()),
            PlaceProjection::CallReturn(call) => values.push(format!("call_return{}", call.0)),
        }
    }
    values
}

fn contains_any_folded(candidate: &str, values: &[String]) -> bool {
    if values.is_empty() {
        return false;
    }
    let candidate = candidate.to_ascii_lowercase();
    values
        .iter()
        .map(|value| value.to_ascii_lowercase())
        .any(|value| candidate.contains(&value))
}

fn http_source_label(label: &str) -> bool {
    [
        "source_kind=PathParam",
        "source_kind=QueryString",
        "source_kind=RequestBody",
        "source_kind=RequestHeader",
        "source_kind=Cookie",
    ]
    .contains(&label)
}

fn logger_candidate(candidate: &str) -> bool {
    let candidate = candidate.to_ascii_lowercase();
    candidate == "log"
        || candidate == "print"
        || candidate == "printf"
        || candidate == "println"
        || candidate == "log.print"
        || candidate == "log.printf"
        || candidate == "log.println"
        || candidate == "console.log"
        || candidate == "logger.log"
        || candidate == "logger.info"
        || candidate == "logger.warn"
        || candidate == "logger.error"
        || candidate.ends_with(".log")
        || candidate.ends_with(".info")
        || candidate.ends_with(".warn")
        || candidate.ends_with(".error")
}

fn policy_precision_from_data_flow(precision: DataFlowPrecision) -> PolicyPrecision {
    match precision {
        DataFlowPrecision::Exact => PolicyPrecision::Exact,
        DataFlowPrecision::SetupAware => PolicyPrecision::SetupAware,
        DataFlowPrecision::Syntax => PolicyPrecision::Syntax,
        DataFlowPrecision::Conservative => PolicyPrecision::Conservative,
        DataFlowPrecision::Heuristic => PolicyPrecision::Heuristic,
        DataFlowPrecision::Unknown => PolicyPrecision::Unknown,
    }
}

fn data_flow_path_status_label(status: DataFlowPathStatus) -> &'static str {
    match status {
        DataFlowPathStatus::Found => "found",
        DataFlowPathStatus::NotFound => "not_found",
        DataFlowPathStatus::Unknown => "unknown",
        DataFlowPathStatus::BudgetExceeded => "budget_exceeded",
    }
}

fn data_flow_edge_step_label(kind: DataFlowEdgeKind) -> &'static str {
    match kind {
        DataFlowEdgeKind::LocalBinding
        | DataFlowEdgeKind::LocalAssignment
        | DataFlowEdgeKind::LocalUse
        | DataFlowEdgeKind::LocalRead
        | DataFlowEdgeKind::LocalWrite
        | DataFlowEdgeKind::FieldProjection
        | DataFlowEdgeKind::IndexProjection
        | DataFlowEdgeKind::Dereference
        | DataFlowEdgeKind::AddressOf => "local_value",
        DataFlowEdgeKind::ReturnValue => "return_value",
        DataFlowEdgeKind::CallArgumentToParameter
        | DataFlowEdgeKind::CallArgumentToReturn
        | DataFlowEdgeKind::CallReturnToUse
        | DataFlowEdgeKind::ReceiverToMethod => "call_boundary",
        DataFlowEdgeKind::SummaryTito | DataFlowEdgeKind::SummaryProjected => "summary",
        DataFlowEdgeKind::UnknownFlow | DataFlowEdgeKind::HavocFlow => "unknown",
        DataFlowEdgeKind::BudgetTruncated => "budget",
        DataFlowEdgeKind::SourceIntroduction => "source",
        DataFlowEdgeKind::Sanitizer => "sanitizer",
        DataFlowEdgeKind::Barrier => "barrier",
        DataFlowEdgeKind::Model => "model",
    }
}

fn data_flow_confidence_label(confidence: DataFlowConfidence) -> &'static str {
    match confidence {
        DataFlowConfidence::High => "high",
        DataFlowConfidence::Medium => "medium",
        DataFlowConfidence::Low => "low",
    }
}

fn data_flow_confidence_rank(confidence: DataFlowConfidence) -> u8 {
    match confidence {
        DataFlowConfidence::High => 3,
        DataFlowConfidence::Medium => 2,
        DataFlowConfidence::Low => 1,
    }
}

fn policy_precision_label(precision: PolicyPrecision) -> &'static str {
    match precision {
        PolicyPrecision::Exact => "exact",
        PolicyPrecision::SetupAware => "setup_aware",
        PolicyPrecision::Syntax => "syntax",
        PolicyPrecision::Conservative => "conservative",
        PolicyPrecision::Heuristic => "heuristic",
        PolicyPrecision::Unknown => "unknown",
    }
}

#[derive(Debug, Clone)]
struct SearchState<'a> {
    function: FunctionId,
    path: Vec<&'a RefinedCallEdgeFact>,
}

#[derive(Debug, Clone)]
struct ControlCallEvent {
    function: FunctionId,
    block: Option<BasicBlockId>,
    /// MIR body and operation of the call, used to walk definitions between
    /// this call and a later branch or call in the same body.
    body: MirBodyId,
    operation: MirOpId,
    site: CallSiteId,
    /// Place holding the call's returned value, when the frontend recorded one.
    result: Option<PlaceId>,
    direct_identifier: bool,
    /// Synchronous invocation preserves ordering even if the source
    /// arguments cannot establish the identities of the actual arguments.
    remapped_arguments: bool,
    arguments: Vec<PlaceId>,
    file: String,
    range: crate::diagnostics::TextRange,
    target_label: String,
    candidates: Vec<String>,
    scheduled: bool,
    alternative: bool,
    order: ControlOrder,
    order_source: &'static str,
    status: CallTargetStatus,
    precision: CallPrecision,
    confidence: Option<RefinedCallConfidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ControlOrder {
    order_source_rank: u8,
    operation_ordinal: u32,
    line: u32,
    col: u32,
    byte: u32,
    /// Resolved callsite identity text used only for deterministic ordering.
    /// Never a StableKeyId — allocation order must not affect control order.
    stable_key_text: String,
}

#[derive(Debug, Clone, Copy)]
struct OperationOrder {
    operation_ordinal: u32,
    source_rank: u8,
    source: &'static str,
}

fn call_sites_by_id(db: &AnalysisDb) -> BTreeMap<CallSiteId, &CallSiteFact> {
    db.call_sites().iter().map(|site| (site.id, site)).collect()
}

const SCHEDULED_CALLBACK: &str = "scheduled_callback";
const ALTERNATIVE_TARGET: &str = "alternative_call_target";

fn exceptional_exits(db: &AnalysisDb) -> BTreeSet<BasicBlockId> {
    db.cfg_blocks()
        .iter()
        .filter(|block| block.kind == BasicBlockKind::ExitExceptional)
        .map(|block| block.id)
        .collect()
}

enum ControlProof<'a> {
    Guard(&'a GuardPattern),
    Cleanup(&'a EventPattern),
}

fn ordered_control_call_events(
    db: &AnalysisDb,
    minimum_precision: PolicyPrecision,
    proof: ControlProof<'_>,
) -> Vec<ControlCallEvent> {
    let proof_names = match proof {
        ControlProof::Guard(pattern) => pattern.values(),
        ControlProof::Cleanup(pattern) => pattern.values(),
    };
    let site_by_id = call_sites_by_id(db);
    let operation_orders = control_orders_by_operation(db);
    let blocks = cfg_blocks_by_operation(db);
    let mut events = Vec::new();
    let mut alternatives = BTreeSet::new();
    let mut forwarded_guards = BTreeSet::new();
    // If a non-callable guard exits the function, it cannot reach the
    // protected operation. A non-callable cleanup instead leaves the
    // resource outstanding even when the exception is uncaught.
    let exits = match proof {
        ControlProof::Guard(_) => exceptional_exits(db),
        ControlProof::Cleanup(_) => BTreeSet::new(),
    };
    let unwinding = db
        .cfg_edges()
        .iter()
        .filter(|edge| edge.kind == CfgEdgeKind::ImplicitThrow && !exits.contains(&edge.to_block))
        .map(|edge| edge.from_block)
        .collect::<BTreeSet<_>>();

    for edge in db.refined_call_edges() {
        let accepted = precision_meets(edge.precision, minimum_precision);
        let direct = edge.language.is_ts_family() && !edge.is_scheduled_callback();
        // Open rows describe possible callees for which no name is known.
        // Matching every named alternative is insufficient at such a site.
        if direct && edge.status != CallTargetStatus::Resolved {
            alternatives.insert(edge.site);
        }
        if !accepted && !direct {
            continue;
        }
        if let Some(event) =
            control_event_for_edge(db, edge, &site_by_id, &operation_orders, &blocks)
        {
            // A whole-site proof must hold for every direct alternative,
            // including targets below the query's display threshold.
            if direct {
                if event.remapped_arguments
                    && explicit_values_match_preferred(proof_names, &event.candidates, &[])
                {
                    forwarded_guards.insert(event.site);
                }
                // Even a single exact callable target does not exclude null
                // or another non-callable value. An unwind can then reach a
                // handler before invocation. A fixed function binding does
                // not need this additional callability assumption.
                let can_fail_before_call = event.block.is_some_and(|b| unwinding.contains(&b))
                    && !db.call_targets_by_site(edge.site).iter().any(|target| {
                        target.algorithm == CallAlgorithm::DirectReference
                            && target.status == CallTargetStatus::Resolved
                            && target.target_function.is_some()
                    });
                if can_fail_before_call
                    || !explicit_values_match_preferred(proof_names, &event.candidates, &[])
                {
                    alternatives.insert(edge.site);
                }
            }
            if accepted {
                events.push(event);
            }
        }
    }
    for event in &mut events {
        event.alternative = alternatives.contains(&event.site);
        if forwarded_guards.contains(&event.site)
            && explicit_values_match_preferred(proof_names, &event.candidates, &[])
        {
            event.remapped_arguments = true;
        }
    }

    events.sort_by(|left, right| {
        (
            left.function,
            &left.order,
            left.target_label.as_str(),
            left.file.as_str(),
        )
            .cmp(&(
                right.function,
                &right.order,
                right.target_label.as_str(),
                right.file.as_str(),
            ))
    });
    events
}

fn control_orders_by_operation(db: &AnalysisDb) -> BTreeMap<(MirBodyId, MirOpId), OperationOrder> {
    let mut orders = BTreeMap::new();
    for operation in db.mir_operations() {
        insert_operation_order(
            &mut orders,
            (operation.body, operation.id),
            OperationOrder {
                operation_ordinal: operation.ordinal,
                source_rank: 1,
                source: "mir_operation_order",
            },
        );
    }
    for node in db.cfg_nodes() {
        let Some(operation) = node.operation else {
            continue;
        };
        insert_operation_order(
            &mut orders,
            (node.body, operation),
            OperationOrder {
                operation_ordinal: node.operation_ordinal,
                source_rank: 0,
                source: "cfg_operation_order",
            },
        );
    }
    orders
}

fn insert_operation_order(
    orders: &mut BTreeMap<(MirBodyId, MirOpId), OperationOrder>,
    key: (MirBodyId, MirOpId),
    next: OperationOrder,
) {
    orders
        .entry(key)
        .and_modify(|existing| {
            if (next.source_rank, next.operation_ordinal)
                < (existing.source_rank, existing.operation_ordinal)
            {
                *existing = next;
            }
        })
        .or_insert(next);
}

fn control_event_for_edge(
    db: &AnalysisDb,
    edge: &RefinedCallEdgeFact,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
    operation_orders: &BTreeMap<(MirBodyId, MirOpId), OperationOrder>,
    blocks: &BTreeMap<(MirBodyId, MirOpId), BasicBlockId>,
) -> Option<ControlCallEvent> {
    let site = site_by_id.get(&edge.site)?;
    let match_candidates = call_edge_match_candidates(db, edge, site_by_id);
    let candidates = if match_candidates.semantic.is_empty() {
        match_candidates.syntax
    } else {
        match_candidates.semantic
    };
    let target_label = best_call_target_label(db, edge, site_by_id);
    Some(ControlCallEvent {
        function: edge.caller,
        block: blocks.get(&(site.body, site.operation)).copied(),
        body: site.body,
        operation: site.operation,
        site: site.id,
        result: site.result,
        // The TS frontend can identify a method without a receiver
        // place. For complex callees it records only the evidence "call".
        direct_identifier: site.receiver.is_none()
            && matches!(&site.callee, CallCallee::Identifier { name, .. } if name != "call"),
        remapped_arguments: edge.may_remap_arguments(),
        arguments: site.arguments.clone(),
        file: db.path_for(site.file),
        range: site.span.diagnostic_range(),
        target_label,
        candidates,
        scheduled: edge.is_scheduled_callback(),
        alternative: false,
        order: control_order(db, site, operation_orders),
        order_source: control_order_source(site, operation_orders),
        status: edge.status,
        precision: edge.precision,
        confidence: Some(edge.confidence),
    })
}

/// Block of every CFG-placed MIR operation, built once per control-event pass.
fn cfg_blocks_by_operation(db: &AnalysisDb) -> BTreeMap<(MirBodyId, MirOpId), BasicBlockId> {
    db.cfg_nodes()
        .iter()
        .filter_map(|node| {
            node.operation
                .map(|operation| ((node.body, operation), node.block))
        })
        .collect()
}

fn control_order(
    db: &AnalysisDb,
    site: &CallSiteFact,
    operation_orders: &BTreeMap<(MirBodyId, MirOpId), OperationOrder>,
) -> ControlOrder {
    let operation_order = operation_orders.get(&(site.body, site.operation));
    ControlOrder {
        order_source_rank: operation_order.map(|order| order.source_rank).unwrap_or(2),
        operation_ordinal: operation_order
            .map(|order| order.operation_ordinal)
            .unwrap_or(u32::MAX),
        line: site.span.start_line,
        col: site.span.start_col,
        byte: site.span.start_byte,
        stable_key_text: db.resolve_stable_key(site.stable_key).to_string(),
    }
}

fn control_order_source(
    site: &CallSiteFact,
    operation_orders: &BTreeMap<(MirBodyId, MirOpId), OperationOrder>,
) -> &'static str {
    operation_orders
        .get(&(site.body, site.operation))
        .map(|order| order.source)
        .unwrap_or("source_span")
}

fn control_events_by_function(
    events: &[ControlCallEvent],
) -> BTreeMap<FunctionId, Vec<&ControlCallEvent>> {
    let mut by_function = BTreeMap::<FunctionId, Vec<&ControlCallEvent>>::new();
    for event in events {
        by_function.entry(event.function).or_default().push(event);
    }
    by_function
}

fn event_matches_pattern(event: &ControlCallEvent, pattern: &EventPattern) -> bool {
    if pattern.kind() != EventPatternKind::Call {
        return false;
    }
    explicit_values_match_preferred(pattern.values(), &event.candidates, &[])
}

fn guard_matches_event(event: &ControlCallEvent, guard: &GuardPattern) -> bool {
    match guard.kind() {
        GuardPatternKind::CallAny => guard
            .values()
            .iter()
            .any(|value| event.candidates.iter().any(|candidate| candidate == value)),
    }
}

fn control_violation(
    db: &AnalysisDb,
    event: &ControlCallEvent,
    query: PolicyOperation,
    query_digest: &str,
    mut evidence: Vec<(&'static str, String)>,
) -> PolicyViolation {
    evidence.extend([
        ("target", event.target_label.clone()),
        (
            "function",
            function_by_id(db, event.function)
                .map(|function| function.name.clone())
                .unwrap_or_else(|| "<unknown-function>".to_string()),
        ),
        ("control_scope", "same_function".to_string()),
        ("supported_depth", "1".to_string()),
        ("order_source", event.order_source.to_string()),
        ("call_status", call_status_label(event.status).to_string()),
        (
            "call_precision",
            call_precision_label(event.precision).to_string(),
        ),
    ]);
    if let Some(confidence) = event.confidence {
        evidence.push(("confidence", confidence_label(confidence).to_string()));
    }

    PolicyViolation::new(
        query,
        query_digest,
        event.file.clone(),
        event.range,
        control_policy_status(event.status, event.precision),
        control_policy_precision(event.precision),
        evidence
            .into_iter()
            .map(|(label, value)| (label.to_string(), value))
            .collect(),
    )
}

/// A control result that reports "not established" rather than a violation.
///
/// It carries no `uncovered_path` and no `evidence_v1`: there is no path to
/// claim when the relation that would have proved coverage was unavailable.
fn unknown_control_result(
    db: &AnalysisDb,
    event: &ControlCallEvent,
    query: PolicyOperation,
    query_digest: &str,
    evidence: Vec<(&'static str, String)>,
) -> PolicyViolation {
    let mut result = control_violation(db, event, query, query_digest, evidence);
    result.set_status(PolicyStatus::Unknown);
    result.set_precision(PolicyPrecision::Unknown);
    result
}

fn control_policy_status(status: CallTargetStatus, precision: CallPrecision) -> PolicyStatus {
    match status {
        CallTargetStatus::BudgetExceeded => PolicyStatus::BudgetExceeded,
        CallTargetStatus::Unsupported => PolicyStatus::Unsupported,
        CallTargetStatus::SetupMissing => PolicyStatus::Unknown,
        CallTargetStatus::Unresolved => match precision {
            CallPrecision::Unknown | CallPrecision::Unsupported => PolicyStatus::Unknown,
            CallPrecision::Exact
            | CallPrecision::SetupAware
            | CallPrecision::Conservative
            | CallPrecision::Heuristic
            | CallPrecision::Ambiguous => PolicyStatus::Heuristic,
        },
        CallTargetStatus::Resolved
        | CallTargetStatus::Ambiguous
        | CallTargetStatus::Rejected
        | CallTargetStatus::Unreachable => PolicyStatus::Heuristic,
    }
}

fn control_policy_precision(precision: CallPrecision) -> PolicyPrecision {
    min_policy_precision([
        PolicyPrecision::Conservative,
        policy_precision_from_call_precision(precision),
    ])
}

fn refined_adjacency<'a>(
    db: &'a AnalysisDb,
    query: &ReachQuery,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
) -> BTreeMap<FunctionId, Vec<&'a RefinedCallEdgeFact>> {
    let mut adjacency: BTreeMap<FunctionId, Vec<&RefinedCallEdgeFact>> = BTreeMap::new();
    for edge in db.refined_call_edges() {
        if !query.include_tests
            && site_by_id
                .get(&edge.site)
                .is_some_and(|site| file_or_function_is_test(db, site.file, site.caller))
        {
            continue;
        }
        if edge_is_query_candidate(edge, query) {
            adjacency.entry(edge.caller).or_default().push(edge);
        }
    }
    for edges in adjacency.values_mut() {
        edges.sort_by(|left, right| {
            (
                best_call_target_label(db, left, site_by_id),
                db.resolve_stable_key(left.stable_key).as_ref(),
            )
                .cmp(&(
                    best_call_target_label(db, right, site_by_id),
                    db.resolve_stable_key(right.stable_key).as_ref(),
                ))
        });
    }
    adjacency
}

fn selected_reachability_roots<'a>(
    db: &'a AnalysisDb,
    query: &ReachQuery,
) -> Vec<&'a ReachabilityRootFact> {
    let mut roots = db
        .reachability_roots()
        .iter()
        .filter(|root| {
            query.include_tests
                || (root.kind != RootKind::Test
                    && !function_by_id(db, root.target_function).is_some_and(|f| f.is_test))
        })
        .filter(|root| {
            query.roots.is_empty()
                || query
                    .roots
                    .iter()
                    .any(|pattern| call_pattern_matches_root(db, pattern, root))
        })
        .collect::<Vec<_>>();
    roots.sort_by(|left, right| {
        (
            root_label(db, left),
            db.resolve_stable_key(left.stable_key).as_ref(),
        )
            .cmp(&(
                root_label(db, right),
                db.resolve_stable_key(right.stable_key).as_ref(),
            ))
    });
    roots
}

fn call_pattern_matches_edge(
    db: &AnalysisDb,
    pattern: &EventPattern,
    edge: &RefinedCallEdgeFact,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
) -> bool {
    if pattern.kind() != EventPatternKind::Call {
        return false;
    }
    let candidates = call_edge_match_candidates(db, edge, site_by_id);
    explicit_values_match_preferred(pattern.values(), &candidates.semantic, &candidates.syntax)
}

fn call_pattern_matches_root(
    db: &AnalysisDb,
    pattern: &EventPattern,
    root: &ReachabilityRootFact,
) -> bool {
    if pattern.kind() != EventPatternKind::Call {
        return false;
    }
    let mut candidates = vec![
        root.kind.as_str().to_string(),
        format!("root.{}", root.kind.as_str()),
        root_label(db, root),
    ];
    if let Some(function) = function_by_id(db, root.target_function) {
        candidates.push(function.name.clone());
    }
    if let Some(symbol) = root
        .target_symbol
        .and_then(|symbol| db.symbol_by_id(symbol))
    {
        candidates.push(symbol.name.clone());
        candidates.push(symbol.qualified_name.clone());
    }
    pattern
        .values()
        .iter()
        .any(|value| candidates.iter().any(|candidate| candidate == value))
}

#[derive(Debug, Clone, Default)]
struct CallMatchCandidates {
    semantic: Vec<String>,
    syntax: Vec<String>,
}

impl CallMatchCandidates {
    fn all(&self) -> impl Iterator<Item = &String> {
        self.semantic.iter().chain(self.syntax.iter())
    }
}

fn call_edge_match_candidates(
    db: &AnalysisDb,
    edge: &RefinedCallEdgeFact,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
) -> CallMatchCandidates {
    let mut semantic = Vec::new();
    if let Some(synthetic_target) = &edge.synthetic_target
        && synthetic_target_is_user_matchable(synthetic_target)
    {
        semantic.push(synthetic_target.clone());
        if edge.language.is_ts_family()
            && edge.algorithm == CallAlgorithm::ImportBinding
            && !edge.is_scheduled_callback()
        {
            // The package edge supersedes the graph's import placeholder.
            // Keep the names that policies could match on the binding.
            for target in db.call_targets_by_site(edge.site) {
                if target.algorithm == CallAlgorithm::ImportBinding
                    && target.target_function.is_none()
                    && let Some(symbol) = target.target_symbol.and_then(|id| db.symbol_by_id(id))
                {
                    semantic.push(symbol.name.clone());
                    semantic.push(symbol.qualified_name.clone());
                }
            }
            if let Some(site) = site_by_id.get(&edge.site) {
                semantic.push(call_site_label(site));
            }
        }
    }
    if let Some(symbol) = edge
        .target_symbol
        .and_then(|symbol| db.symbol_by_id(symbol))
    {
        semantic.push(symbol.name.clone());
        semantic.push(symbol.qualified_name.clone());
    }
    if let Some(function) = edge.target_function {
        if let Some(fact) = function_by_id(db, function) {
            semantic.push(fact.name.clone());
        }
        semantic.extend(typed_go_callee_names(db, function));
    }
    let mut syntax = Vec::new();
    if let Some(site) = site_by_id.get(&edge.site)
        && !edge.hides_written_name()
    {
        syntax.push(call_site_label(site));
    }
    semantic.sort();
    semantic.dedup();
    syntax.sort();
    syntax.dedup();
    CallMatchCandidates { semantic, syntax }
}

/// The names a callee the typed Go frontend resolved answers to besides its
/// declared name. Such a callee has no symbol, so these stand in for the names
/// a Go symbol carries — the package-qualified and bare names (`example.com/app.Save`
/// and `Save` for a method) — beside the frontend's own qualified name
/// (`(*example.com/app.Repo).Save`).
fn typed_go_callee_names(db: &AnalysisDb, function: FunctionId) -> Vec<String> {
    let Some(position) = db.go_types_index().function_by_id.get(&function) else {
        return Vec::new();
    };
    let fact = &db.go_semantic_functions()[*position];
    let bare = fact.name.rsplit('.').next().unwrap_or(&fact.name);
    vec![
        fact.qualified.clone(),
        format!("{}.{bare}", fact.package_path),
        bare.to_string(),
    ]
}

fn synthetic_target_is_user_matchable(target: &str) -> bool {
    !target.starts_with("ts-js:")
        && !target.starts_with("go:")
        && !target.starts_with("framework:")
        && !target.starts_with("synthetic:")
}

fn explicit_values_match_preferred(
    values: &[String],
    semantic: &[String],
    syntax: &[String],
) -> bool {
    let candidates = if semantic.is_empty() {
        syntax
    } else {
        semantic
    };
    values
        .iter()
        .any(|value| candidates.iter().any(|candidate| candidate == value))
}

fn best_call_target_label(
    db: &AnalysisDb,
    edge: &RefinedCallEdgeFact,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
) -> String {
    if let Some(symbol) = edge
        .target_symbol
        .and_then(|symbol| db.symbol_by_id(symbol))
    {
        if !symbol.qualified_name.is_empty() {
            return symbol.qualified_name.clone();
        }
        return symbol.name.clone();
    }
    if let Some(function) = edge.target_function {
        // A callee the typed Go frontend resolved has no symbol; its qualified
        // name is the frontend's, which for a function is the symbol's form.
        if let Some(position) = db.go_types_index().function_by_id.get(&function) {
            return db.go_semantic_functions()[*position].qualified.clone();
        }
        if let Some(function) = function_by_id(db, function) {
            return function.name.clone();
        }
    }
    if let Some(synthetic_target) = &edge.synthetic_target
        && synthetic_target_is_user_matchable(synthetic_target)
    {
        return synthetic_target.clone();
    }
    site_by_id
        .get(&edge.site)
        .map(|site| call_site_label(site))
        .unwrap_or_else(|| "<unknown-call>".to_string())
}

fn call_site_label(site: &CallSiteFact) -> String {
    match &site.callee {
        CallCallee::Identifier { name, .. } => name.clone(),
        CallCallee::Member { property, .. } => property.clone(),
        CallCallee::Constructor { name, .. } => name
            .clone()
            .unwrap_or_else(|| "<anonymous-constructor>".to_string()),
        CallCallee::Index { .. } => "<index-call>".to_string(),
        CallCallee::Super => "super".to_string(),
        CallCallee::Import => "import".to_string(),
        CallCallee::FunctionValue { .. } => "<function-value>".to_string(),
        CallCallee::Unknown { reason } => format!("unknown:{reason:?}"),
    }
}

fn violation_for_edge(
    db: &AnalysisDb,
    edge: &RefinedCallEdgeFact,
    site_by_id: &BTreeMap<CallSiteId, &CallSiteFact>,
    query: PolicyOperation,
    query_digest: &str,
    precision: PolicyPrecision,
    mut evidence: Vec<(&'static str, String)>,
) -> PolicyViolation {
    let (file, range) = site_by_id.get(&edge.site).map_or_else(
        || {
            (
                "<unknown>".to_string(),
                crate::diagnostics::TextRange::point(1, 1),
            )
        },
        |site| (db.path_for(site.file), site.span.diagnostic_range()),
    );
    evidence.extend([
        ("call_status", call_status_label(edge.status).to_string()),
        (
            "call_precision",
            call_precision_label(edge.precision).to_string(),
        ),
        ("confidence", confidence_label(edge.confidence).to_string()),
    ]);
    if let Some(reason) = edge.reason {
        evidence.push(("unknown_reason", format!("{reason:?}")));
    }
    PolicyViolation::new(
        query,
        query_digest,
        file,
        range,
        policy_status_from_call_status_and_precision(edge.status, precision),
        precision,
        evidence
            .into_iter()
            .map(|(label, value)| (label.to_string(), value))
            .collect(),
    )
}

trait PolicyViolationExt {
    fn with_budget_exceeded(self, budget: &'static str) -> Self;
}

impl PolicyViolationExt for PolicyViolation {
    fn with_budget_exceeded(self, budget: &'static str) -> Self {
        let mut diagnostic = self;
        diagnostic.push_evidence("budget", budget);
        diagnostic.set_status(PolicyStatus::BudgetExceeded);
        diagnostic
    }
}

/// Whether a walk goes on from the target of this edge. An edge a correction
/// adds is one the call may take, so a walk that accepts its precision does.
fn traversable(edge: &RefinedCallEdgeFact) -> bool {
    match edge.status {
        CallTargetStatus::Resolved => true,
        CallTargetStatus::Ambiguous => edge.correction().is_some(),
        _ => false,
    }
}

fn edge_is_query_candidate(edge: &RefinedCallEdgeFact, query: &ReachQuery) -> bool {
    confidence_meets(edge.confidence, query.minimum_confidence)
        && (precision_meets(edge.precision, query.minimum_precision) || !traversable(edge))
}

fn policy_status_from_call_status_and_precision(
    status: CallTargetStatus,
    precision: PolicyPrecision,
) -> PolicyStatus {
    match status {
        CallTargetStatus::Resolved => {
            if matches!(
                precision,
                PolicyPrecision::Exact | PolicyPrecision::SetupAware
            ) {
                PolicyStatus::Exact
            } else {
                PolicyStatus::Heuristic
            }
        }
        CallTargetStatus::Ambiguous
        | CallTargetStatus::Rejected
        | CallTargetStatus::Unreachable => PolicyStatus::Heuristic,
        CallTargetStatus::BudgetExceeded => PolicyStatus::BudgetExceeded,
        CallTargetStatus::Unsupported => PolicyStatus::Unsupported,
        CallTargetStatus::Unresolved | CallTargetStatus::SetupMissing => PolicyStatus::Unknown,
    }
}

fn policy_precision_from_call_precision(precision: CallPrecision) -> PolicyPrecision {
    match precision {
        CallPrecision::Exact => PolicyPrecision::Exact,
        CallPrecision::SetupAware => PolicyPrecision::SetupAware,
        CallPrecision::Conservative | CallPrecision::Ambiguous => PolicyPrecision::Conservative,
        CallPrecision::Heuristic => PolicyPrecision::Heuristic,
        CallPrecision::Unknown | CallPrecision::Unsupported => PolicyPrecision::Unknown,
    }
}

fn precision_meets(actual: CallPrecision, minimum: PolicyPrecision) -> bool {
    precision_rank(policy_precision_from_call_precision(actual)) >= precision_rank(minimum)
}

fn precision_rank(precision: PolicyPrecision) -> u8 {
    match precision {
        PolicyPrecision::Exact => 5,
        PolicyPrecision::SetupAware => 4,
        PolicyPrecision::Syntax => 3,
        PolicyPrecision::Conservative => 2,
        PolicyPrecision::Heuristic => 1,
        PolicyPrecision::Unknown => 0,
    }
}

fn confidence_meets(actual: RefinedCallConfidence, minimum: PolicyConfidence) -> bool {
    confidence_rank(policy_confidence_from_refined(actual)) >= confidence_rank(minimum)
}

fn policy_confidence_from_refined(confidence: RefinedCallConfidence) -> PolicyConfidence {
    match confidence {
        RefinedCallConfidence::High => PolicyConfidence::High,
        RefinedCallConfidence::Medium => PolicyConfidence::Medium,
        RefinedCallConfidence::Low => PolicyConfidence::Low,
    }
}

fn confidence_rank(confidence: PolicyConfidence) -> u8 {
    match confidence {
        PolicyConfidence::High => 3,
        PolicyConfidence::Medium => 2,
        PolicyConfidence::Low => 1,
    }
}

fn function_by_id(db: &AnalysisDb, id: FunctionId) -> Option<&FunctionFact> {
    db.functions().iter().find(|function| function.id == id)
}

fn file_or_function_is_test(db: &AnalysisDb, file: FileId, function: FunctionId) -> bool {
    function_by_id(db, function).is_some_and(|function| function.is_test)
        || db.tests().iter().any(|test| test.file == file)
}

fn root_label(db: &AnalysisDb, root: &ReachabilityRootFact) -> String {
    if let Some(symbol) = root
        .target_symbol
        .and_then(|symbol| db.symbol_by_id(symbol))
    {
        if !symbol.qualified_name.is_empty() {
            return symbol.qualified_name.clone();
        }
        return symbol.name.clone();
    }
    function_by_id(db, root.target_function)
        .map(|function| function.name.clone())
        .unwrap_or_else(|| root.kind.as_str().to_string())
}

fn call_status_label(status: CallTargetStatus) -> &'static str {
    match status {
        CallTargetStatus::Resolved => "resolved",
        CallTargetStatus::Ambiguous => "ambiguous",
        CallTargetStatus::Unresolved => "unresolved",
        CallTargetStatus::Unsupported => "unsupported",
        CallTargetStatus::SetupMissing => "setup_missing",
        CallTargetStatus::BudgetExceeded => "budget_exceeded",
        CallTargetStatus::Rejected => "rejected",
        CallTargetStatus::Unreachable => "unreachable",
    }
}

fn call_precision_label(precision: CallPrecision) -> &'static str {
    match precision {
        CallPrecision::Exact => "exact",
        CallPrecision::SetupAware => "setup_aware",
        CallPrecision::Conservative => "conservative",
        CallPrecision::Heuristic => "heuristic",
        CallPrecision::Ambiguous => "ambiguous",
        CallPrecision::Unknown => "unknown",
        CallPrecision::Unsupported => "unsupported",
    }
}

fn confidence_label(confidence: RefinedCallConfidence) -> &'static str {
    match confidence {
        RefinedCallConfidence::High => "high",
        RefinedCallConfidence::Medium => "medium",
        RefinedCallConfidence::Low => "low",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::aliases::facts::{AliasAnswerFact, AliasPrecision, AliasReason};
    use crate::analysis::aliases::store::AliasOutput;
    use crate::analysis::calls::facts::{
        CallAlgorithm, CallEdgeKind, CallProvenance, CallSyntaxKind, CallTargetFact,
        UnresolvedCallReason,
    };
    use crate::analysis::calls::store::CallOutput;
    use crate::analysis::cfg::facts::{
        BasicBlockFact, BasicBlockKind, CfgEdgeFact, CfgFunctionFact, CfgNodeFact, CfgNodeKind,
        CfgPrecision, CfgStatus, CfgView, DominatorFact, PostDominatorFact,
    };
    use crate::analysis::cfg::ids::{
        BasicBlockId, CfgEdgeId, CfgFunctionId, CfgNodeId, DominatorId, PostDominatorId,
    };
    use crate::analysis::cfg::store::CfgOutput;
    use crate::analysis::data_flow::facts::{
        DataFlowAlgorithm, DataFlowConfidence, DataFlowEdgeFact, DataFlowEdgeKind,
        DataFlowModelFact, DataFlowModelKind, DataFlowNodeFact, DataFlowNodeKind,
        DataFlowPrecision, DataFlowProvenance, DataFlowStatus, DataFlowValidation,
    };
    use crate::analysis::data_flow::store::DataFlowOutput;
    use crate::analysis::ids::{
        AliasAnswerId, CallTargetId, DataFlowEdgeId, DataFlowModelId, DataFlowNodeId, MirBodyId,
        MirOpId, MirPredicateId, PlaceId, ReachabilityRootId, RefinedCallEdgeId,
    };
    use crate::analysis::mir::body::{MirBody, MirOutput, MirStatus};
    use crate::analysis::mir::op::{AssignMode, BranchNilTest, MirOperation, MirOperationKind};
    use crate::analysis::reachability::facts::{
        RootPrecision, RootProvenance, RootStatus, compute_reachability_root_stable_key,
    };
    use crate::analysis::reachability::store::{
        REACHABILITY_PROVIDER_ID, ReachabilityProviderOutput,
    };
    use crate::analysis::refined_calls::facts::{RefinedCallTier, RefinedCallValidation};
    use crate::analysis::refined_calls::store::RefinedCallOutput;
    use crate::analysis::types::store::TypeValueAliasOutput;
    use crate::core::{FileId, FunctionFact, Language, Span};
    use std::path::PathBuf;

    #[test]
    fn events_matching_call_returns_provider_backed_violation() {
        let db = policy_query_db(false);

        let violations = matching_events(&db, EventPattern::call("dangerous"));

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Exact);
        assert_eq!(violations[0].precision(), PolicyPrecision::SetupAware);
    }

    #[test]
    fn events_matching_uses_syntax_function_calls_without_call_site_facts() {
        let db = policy_query_db_with_syntax_function_call("client.dangerous");

        let violations = matching_events(&db, EventPattern::call("dangerous"));

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Heuristic);
        assert_eq!(violations[0].precision(), PolicyPrecision::Syntax);
        let diagnostic = violations[0].diagnostic("local/test", "event");
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "event_source" && evidence.value == "syntax_function_calls"
        }));
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "target" && evidence.value == "client.dangerous"
        }));
    }

    #[test]
    fn events_matching_call_prefers_semantic_target_over_syntax_label() {
        let db = policy_query_db_with_syntax_label_resolved_to_different_target();

        assert!(matching_events(&db, EventPattern::call("dangerous")).is_empty());
        assert_eq!(
            matching_events(&db, EventPattern::call("safeTarget")).len(),
            1
        );
    }

    #[test]
    fn events_matching_call_uses_syntax_label_for_internal_synthetic_target() {
        let db = policy_query_db_with_internal_synthetic_target();

        assert_eq!(
            matching_events(&db, EventPattern::call("dangerous")).len(),
            1
        );
    }

    #[test]
    fn calls_forbidden_reachable_finds_target_from_root() {
        let db = policy_query_db(false);
        let mut query = ReachQuery::new(EventPattern::call("dangerous"));
        query.roots = vec![EventPattern::call("main")];

        let violations = forbidden_reachable(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Exact);
        assert_eq!(violations[0].precision(), PolicyPrecision::SetupAware);
    }

    #[test]
    fn policy_query_findings_carry_replayable_evidence() {
        let db = policy_query_db(false);
        let mut query = ReachQuery::new(EventPattern::call("dangerous"));
        query.roots = vec![EventPattern::call("main")];

        let violations = forbidden_reachable(&db, query);
        assert!(!violations.is_empty());

        let with_path = violations
            .iter()
            .map(|violation| violation.diagnostic("local/test", "reachable"))
            .filter(|diagnostic| {
                diagnostic
                    .evidence_v1
                    .as_ref()
                    .and_then(|evidence| evidence.as_value().get("paths"))
                    .and_then(|paths| paths.as_array())
                    .is_some_and(|paths| !paths.is_empty())
            })
            .collect::<Vec<_>>();
        let coverage = (with_path.len() as f64) / (violations.len() as f64);
        assert!(
            coverage > 0.90,
            "expected >90% policy-query findings with evidence paths, got {:.1}% ({}/{})",
            coverage * 100.0,
            with_path.len(),
            violations.len()
        );

        let evidence = with_path[0]
            .evidence_v1
            .as_ref()
            .expect("structured evidence")
            .as_value();
        assert!(
            evidence["bundle"]["replay_key"]
                .as_str()
                .is_some_and(|key| !key.is_empty())
        );
        assert!(evidence["unknowns"].as_array().is_some());
        assert!(evidence["limits"].as_object().is_some());
    }

    #[test]
    fn calls_forbidden_reachable_excludes_test_roots_by_default() {
        let db = policy_query_db(true);
        let query = ReachQuery::new(EventPattern::call("dangerous"));

        assert!(forbidden_reachable(&db, query.clone()).is_empty());

        let mut include_tests = query;
        include_tests.include_tests = true;
        assert_eq!(forbidden_reachable(&db, include_tests).len(), 1);
    }

    #[test]
    fn calls_forbidden_reachable_surfaces_unresolved_matching_target() {
        let db = policy_query_db_with_unresolved_target();
        let mut query = ReachQuery::new(EventPattern::call("dangerous"));
        query.minimum_precision = PolicyPrecision::Unknown;
        let violations = forbidden_reachable(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Unknown);
        assert_eq!(violations[0].precision(), PolicyPrecision::Unknown);
    }

    #[test]
    fn calls_forbidden_reachable_surfaces_unresolved_matching_target_at_default_precision() {
        let db = policy_query_db_with_unresolved_target();
        let violations = forbidden_reachable(&db, ReachQuery::new(EventPattern::call("dangerous")));

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Unknown);
        assert_eq!(violations[0].precision(), PolicyPrecision::Unknown);
    }

    #[test]
    fn calls_forbidden_reachable_marks_budget_when_path_cap_truncates() {
        let db = policy_query_db_with_two_matching_targets();
        let mut query = ReachQuery::new(EventPattern::call("dangerous"));
        query.max_paths = 1;

        let violations = forbidden_reachable(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::BudgetExceeded);
        let diagnostic = violations[0].diagnostic("local/test", "dangerous call is reachable");
        assert!(
            diagnostic.evidence.iter().any(
                |evidence| evidence.label == "budget" && evidence.value == "reach_query_budget"
            )
        );
    }

    #[test]
    fn control_flow_missing_guard_reports_call_without_prior_guard() {
        let db = policy_query_db_with_call_sequence(&["dangerous", "authorize"]);
        let query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );

        let violations = missing_guards(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Heuristic);
        assert_eq!(violations[0].precision(), PolicyPrecision::Conservative);
        let diagnostic = violations[0].diagnostic("local/test", "missing guard");
        assert!(
            diagnostic
                .evidence
                .iter()
                .any(|evidence| evidence.label == "policy" && evidence.value == "missing_guard")
        );
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "required_guard" && evidence.value == "authorize"
        }));
    }

    #[test]
    fn control_flow_missing_guard_ignores_prior_guard() {
        let db = policy_query_db_with_call_sequence(&["authorize", "dangerous"]);
        let query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );

        assert!(missing_guards(&db, query).is_empty());
    }

    #[test]
    fn control_flow_missing_guard_prefers_cfg_order_over_mir_order() {
        let db = policy_query_db_with_cfg_ordered_call_sequence(&[
            ("dangerous", 1, 2),
            ("authorize", 2, 1),
        ]);
        let query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );

        assert!(missing_guards(&db, query).is_empty());
    }

    #[test]
    fn control_flow_missing_guard_reports_unknown_when_dominator_relation_is_empty() {
        let db = policy_query_db_with_cfg_ordered_call_sequence(&[
            ("dangerous", 1, 2),
            ("authorize", 2, 1),
        ]);
        let mut query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        query.report_unknown_coverage = true;

        let results = missing_guards(&db, query);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status(), PolicyStatus::Unknown);
        assert_eq!(results[0].precision(), PolicyPrecision::Unknown);
        assert!(has_evidence(
            &results[0],
            "dominance_evidence",
            DOMINANCE_EMPTY_RELATION
        ));
    }

    #[test]
    fn control_flow_missing_guard_reports_unknown_when_operation_has_no_cfg_block() {
        let db = policy_query_db_with_cfg_calls(
            &[
                CfgCall::new("authorize", 1, 1),
                CfgCall::new("dangerous", 2, 2).unplaced(),
            ],
            &[(2, 1)],
        );
        let mut query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        query.report_unknown_coverage = true;

        let results = missing_guards(&db, query);

        assert_eq!(results.len(), 1);
        assert!(has_evidence(
            &results[0],
            "dominance_evidence",
            DOMINANCE_MISSING_BLOCK_IDS
        ));
    }

    #[test]
    fn control_flow_missing_guard_unknown_result_carries_no_uncovered_path() {
        let db = policy_query_db_with_cfg_ordered_call_sequence(&[
            ("dangerous", 1, 2),
            ("authorize", 2, 1),
        ]);
        let mut query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        query.report_unknown_coverage = true;

        let results = missing_guards(&db, query);
        let diagnostic = results[0].diagnostic("local/test", "coverage unknown");

        assert!(diagnostic.evidence_v1.is_none());
        assert!(
            !diagnostic
                .evidence
                .iter()
                .any(|evidence| evidence.label == "uncovered_path")
        );
    }

    #[test]
    fn control_flow_missing_guard_holds_with_immediate_only_dominators() {
        let db = policy_query_db_with_cfg_calls(
            &[
                CfgCall::new("authorize", 1, 1),
                CfgCall::new("intermediate", 2, 2),
                CfgCall::new("dangerous", 3, 3),
            ],
            &[(3, 2), (2, 1)],
        );
        let mut query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        query.report_unknown_coverage = true;

        assert!(missing_guards(&db, query).is_empty());
    }

    #[test]
    fn control_flow_missing_guard_reports_violation_when_dominance_is_refuted() {
        let db = policy_query_db_with_cfg_calls(
            &[
                CfgCall::new("authorize", 1, 1),
                CfgCall::new("dangerous", 2, 2),
            ],
            &[(1, 1)],
        );
        let mut query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        query.report_unknown_coverage = true;

        let results = missing_guards(&db, query);

        assert_eq!(results.len(), 1);
        assert!(has_evidence(
            &results[0],
            "dominance_evidence",
            "dominator_relation"
        ));
    }

    #[test]
    fn control_flow_missing_guard_keeps_fail_open_behavior_by_default() {
        let db = policy_query_db_with_cfg_ordered_call_sequence(&[
            ("dangerous", 1, 2),
            ("authorize", 2, 1),
        ]);
        let query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );

        assert!(missing_guards(&db, query).is_empty());
    }

    #[test]
    fn control_flow_missing_cleanup_reports_unknown_when_postdominator_relation_is_empty() {
        let db =
            policy_query_db_with_cfg_ordered_call_sequence(&[("Begin", 1, 1), ("Close", 2, 2)]);
        let mut query =
            LifecycleQuery::new(EventPattern::call("Begin"), EventPattern::call("Close"));
        query.report_unknown_coverage = true;

        let results = missing_cleanup(&db, query);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status(), PolicyStatus::Unknown);
        assert!(has_evidence(
            &results[0],
            "dominance_evidence",
            DOMINANCE_EMPTY_RELATION
        ));
    }

    #[test]
    fn control_flow_missing_cleanup_reports_unknown_when_operation_has_no_cfg_block() {
        let db = policy_query_db_with_cfg_calls(
            &[
                CfgCall::new("Begin", 1, 1),
                CfgCall::new("Close", 2, 2).unplaced(),
            ],
            &[(1, 2)],
        );
        let mut query =
            LifecycleQuery::new(EventPattern::call("Begin"), EventPattern::call("Close"));
        query.report_unknown_coverage = true;

        let results = missing_cleanup(&db, query);

        assert_eq!(results.len(), 1);
        assert!(has_evidence(
            &results[0],
            "dominance_evidence",
            DOMINANCE_MISSING_BLOCK_IDS
        ));
    }

    #[test]
    fn control_flow_missing_cleanup_keeps_fail_open_behavior_by_default() {
        let db =
            policy_query_db_with_cfg_ordered_call_sequence(&[("Begin", 1, 1), ("Close", 2, 2)]);
        let query = LifecycleQuery::new(EventPattern::call("Begin"), EventPattern::call("Close"));

        assert!(missing_cleanup(&db, query).is_empty());
    }

    #[test]
    fn control_flow_missing_guard_falls_back_to_mir_order_when_cfg_is_absent() {
        let db =
            policy_query_db_with_mir_ordered_call_sequence(&[("dangerous", 2), ("authorize", 1)]);
        let query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );

        assert!(missing_guards(&db, query).is_empty());
    }

    #[test]
    fn control_flow_missing_guard_ignores_write_field_until_backed() {
        let db = policy_query_db_with_call_sequence(&["dangerous"]);
        let query = GuardQuery::new(
            EventPattern::write_field("account.balance"),
            GuardPattern::call_any(["authorize"]),
        );

        assert!(missing_guards(&db, query).is_empty());
    }

    #[test]
    fn control_flow_missing_guard_marks_budget_when_path_cap_truncates() {
        let db = policy_query_db_with_two_matching_targets();
        let mut query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        query.max_paths = 1;

        let violations = missing_guards(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::BudgetExceeded);
        let diagnostic = violations[0].diagnostic("local/test", "missing guard");
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "budget" && evidence.value == "control_flow_query_budget"
        }));
    }

    #[test]
    fn guard_outcome_covers_checked_error_that_returns() {
        let db = checked_error_guard_db(GuardShape::default());

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome(), PolicyOutcome::Covered);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_CHECKED_ERROR_EXITS
        ));
    }

    #[test]
    fn guard_outcome_covered_result_has_no_diagnostic() {
        let db = checked_error_guard_db(GuardShape::default());

        let results = guard_outcomes(&db, checked_error_query());

        assert!(results[0].diagnostic("local/test", "covered").is_none());
    }

    #[test]
    fn guard_outcome_covered_marks_identity_unchecked() {
        let db = checked_error_guard_db(GuardShape::default());

        let results = guard_outcomes(&db, checked_error_query());

        assert!(outcome_evidence(
            &results[0],
            "identity_binding",
            IDENTITY_UNCHECKED
        ));
    }

    #[test]
    fn guard_outcome_violates_missing_guard() {
        let db = policy_query_db_with_call_sequence(&["dangerous"]);

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_GUARD_MISSING
        ));
    }

    #[test]
    fn guard_outcome_violates_write_before_guard() {
        let db = policy_query_db_with_call_sequence(&["dangerous", "authorize"]);

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_GUARD_NOT_ORDERED_BEFORE
        ));
    }

    #[test]
    fn guard_outcome_violates_ignored_error() {
        let db = checked_error_guard_db(GuardShape {
            tests_result: false,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_RESULT_NEVER_TESTED
        ));
    }

    #[test]
    fn guard_outcome_violates_conditional_branch_guard() {
        let db = checked_error_guard_db(GuardShape {
            guard_dominates: false,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_GUARD_DOES_NOT_DOMINATE
        ));
    }

    #[test]
    fn guard_outcome_violates_logged_error_without_exit() {
        let db = checked_error_guard_db(GuardShape {
            error_path_reaches_operation: true,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_ERROR_PATH_REACHES_OPERATION
        ));
    }

    #[test]
    fn guard_outcome_unknown_for_shadowed_error_definition() {
        let db = checked_error_guard_db(GuardShape {
            intervening_write: true,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Unknown);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_AMBIGUOUS_ERROR_DEFINITION
        ));
    }

    #[test]
    fn guard_outcome_unknown_when_nil_test_is_partial() {
        let db = checked_error_guard_db(GuardShape {
            nil_test: Some(BranchNilTest::NilEdgeOnly { nil_on_true: false }),
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Unknown);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_PARTIAL_NIL_TEST
        ));
    }

    #[test]
    fn guard_outcome_unknown_when_error_test_is_not_a_nil_comparison() {
        let db = checked_error_guard_db(GuardShape {
            nil_test: None,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Unknown);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_UNRECOGNIZED_ERROR_TEST
        ));
    }

    #[test]
    fn guard_outcome_unknown_when_dominator_relation_is_empty() {
        let db = checked_error_guard_db(GuardShape {
            dominator_rows: false,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Unknown);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            DOMINANCE_EMPTY_RELATION
        ));
    }

    #[test]
    fn guard_outcome_violates_guard_in_unused_closure() {
        let db = checked_error_guard_db(GuardShape {
            guard_in_other_body: true,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_GUARD_MISSING
        ));
    }

    #[test]
    fn guard_outcome_covers_guard_and_write_in_same_closure_body() {
        let db = checked_error_guard_db(GuardShape {
            outer_body_call: Some("withTransaction"),
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome(), PolicyOutcome::Covered);
    }

    #[test]
    fn guard_outcome_without_checked_error_covers_on_dominance_alone() {
        let db = checked_error_guard_db(GuardShape {
            tests_result: false,
            ..GuardShape::default()
        });
        let query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );

        let results = guard_outcomes(&db, query);

        assert_eq!(results[0].outcome(), PolicyOutcome::Covered);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_GUARD_DOMINATES_OPERATION
        ));
    }

    #[test]
    fn guard_outcome_budget_exceeded_on_path_cap() {
        let db = policy_query_db_with_two_matching_targets();
        let mut query = checked_error_query();
        query.max_paths = 1;

        let results = guard_outcomes(&db, query);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status(), PolicyStatus::BudgetExceeded);
        let diagnostic = results[0]
            .diagnostic("local/test", "budget")
            .expect("non-covered results carry a diagnostic");
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "budget" && evidence.value == BUDGET_GUARD_OUTCOME_QUERY
        }));
    }

    #[test]
    fn guard_outcome_binds_same_place_argument() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::SamePlace,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, bound_identity_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Covered);
        assert!(outcome_evidence(
            &results[0],
            "identity_binding",
            IDENTITY_SAME_PLACE
        ));
    }

    #[test]
    fn guard_outcome_binds_projection_extension_argument() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::ProjectionExtension,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, bound_identity_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Covered);
        assert!(outcome_evidence(
            &results[0],
            "identity_binding",
            IDENTITY_PROJECTION_EXTENSION
        ));
    }

    #[test]
    fn guard_outcome_binds_must_alias_argument() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::Alias(AliasStatus::MustAlias),
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, bound_identity_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Covered);
        assert!(outcome_evidence(
            &results[0],
            "identity_binding",
            IDENTITY_MUST_ALIAS
        ));
    }

    #[test]
    fn guard_outcome_violates_no_alias_argument() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::Alias(AliasStatus::NoAlias),
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, bound_identity_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_IDENTITY_MISMATCH
        ));
    }

    #[test]
    fn guard_outcome_unknown_for_may_alias_argument() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::Alias(AliasStatus::MayAlias),
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, bound_identity_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Unknown);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_ALIAS_INDETERMINATE
        ));
    }

    #[test]
    fn guard_outcome_unknown_when_no_alias_row_relates_the_arguments() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::NoAliasRow,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, bound_identity_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Unknown);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_ALIAS_INDETERMINATE
        ));
    }

    #[test]
    fn guard_outcome_violates_identity_reassigned_from_distinct_root() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::Reassigned,
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, bound_identity_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Violation);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_IDENTITY_REASSIGNED
        ));
    }

    #[test]
    fn guard_outcome_unknown_for_argument_position_out_of_range() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::SamePlace,
            ..GuardShape::default()
        });
        let mut query = checked_error_query();
        query.argument_binding = Some(ArgumentBinding::new(4, 0));

        let results = guard_outcomes(&db, query);

        assert_eq!(results[0].outcome(), PolicyOutcome::Unknown);
        assert!(outcome_evidence(
            &results[0],
            "reason",
            REASON_ARGUMENT_POSITION_OUT_OF_RANGE
        ));
    }

    #[test]
    fn guard_outcome_without_argument_binding_leaves_identity_unchecked() {
        let db = checked_error_guard_db(GuardShape {
            identity: IdentityShape::Alias(AliasStatus::NoAlias),
            ..GuardShape::default()
        });

        let results = guard_outcomes(&db, checked_error_query());

        assert_eq!(results[0].outcome(), PolicyOutcome::Covered);
        assert!(outcome_evidence(
            &results[0],
            "identity_binding",
            IDENTITY_UNCHECKED
        ));
    }

    #[test]
    fn guard_outcome_query_digest_changes_with_argument_binding() {
        let baseline = checked_error_query();
        let mut bound = baseline.clone();
        bound.argument_binding = Some(ArgumentBinding::new(0, 0));

        assert_ne!(
            baseline.outcome_query_digest(),
            bound.outcome_query_digest()
        );
    }

    #[test]
    fn guard_outcome_query_digest_changes_with_argument_binding_positions() {
        let mut left = checked_error_query();
        left.argument_binding = Some(ArgumentBinding::new(0, 1));
        let mut right = checked_error_query();
        right.argument_binding = Some(ArgumentBinding::new(1, 0));

        assert_ne!(left.outcome_query_digest(), right.outcome_query_digest());
    }

    #[test]
    fn guard_outcome_query_digest_differs_from_missing_guard_digest() {
        let query = checked_error_query();

        assert_ne!(query.query_digest(), query.outcome_query_digest());
    }

    #[test]
    fn control_flow_missing_cleanup_reports_start_without_later_cleanup() {
        let db = policy_query_db_with_call_sequence(&["Begin", "work"]);
        let query =
            LifecycleQuery::new(EventPattern::call("Begin"), EventPattern::call("Rollback"));

        let violations = missing_cleanup(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Heuristic);
        assert_eq!(violations[0].precision(), PolicyPrecision::Conservative);
        let diagnostic = violations[0].diagnostic("local/test", "missing cleanup");
        assert!(
            diagnostic
                .evidence
                .iter()
                .any(|evidence| evidence.label == "policy" && evidence.value == "missing_cleanup")
        );
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "required_cleanup" && evidence.value == "Rollback"
        }));
    }

    #[test]
    fn control_flow_missing_cleanup_ignores_later_cleanup() {
        let db = policy_query_db_with_call_sequence(&["Begin", "work", "Rollback"]);
        let query =
            LifecycleQuery::new(EventPattern::call("Begin"), EventPattern::call("Rollback"));

        assert!(missing_cleanup(&db, query).is_empty());
    }

    #[test]
    fn data_flow_forbidden_reports_http_source_to_call_sink() {
        let db = data_flow_policy_db(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::SourceIntroduction,
            DataFlowStatus::Present,
            Vec::new(),
        )]);

        let violations = forbidden_flows(
            &db,
            FlowQuery::new(
                SourcePattern::http_request(),
                SinkPattern::call("dangerous"),
            ),
        );

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Heuristic);
        assert_eq!(violations[0].precision(), PolicyPrecision::SetupAware);
        let diagnostic = violations[0].diagnostic("local/test", "request reaches sink");
        assert!(
            diagnostic
                .evidence
                .iter()
                .any(|evidence| evidence.label == "policy" && evidence.value == "forbidden_flow")
        );
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "barrier_status" && evidence.value == "not_configured"
        }));
    }

    #[test]
    fn data_flow_forbidden_reports_distinct_sink_call_sites_for_same_place() {
        let db = data_flow_policy_db_with_two_sink_sites_same_place();

        let violations = forbidden_flows(
            &db,
            FlowQuery::new(
                SourcePattern::http_request(),
                SinkPattern::call("dangerous"),
            ),
        );

        assert_eq!(violations.len(), 2);
        assert_ne!(violations[0].stable_key(), violations[1].stable_key());
    }

    #[test]
    fn data_flow_forbidden_call_argument_matches_the_named_position() {
        let db = data_flow_policy_db_with_two_sink_arguments();

        let violations = forbidden_flows(
            &db,
            FlowQuery::new(
                SourcePattern::http_request(),
                SinkPattern::call_argument("dangerous", 1),
            ),
        );

        assert_eq!(violations.len(), 1);
    }

    #[test]
    fn data_flow_forbidden_call_argument_skips_other_positions() {
        let db = data_flow_policy_db_with_two_sink_arguments();

        let violations = forbidden_flows(
            &db,
            FlowQuery::new(
                SourcePattern::http_request(),
                SinkPattern::call_argument("dangerous", 0),
            ),
        );

        assert!(violations.is_empty());
    }

    #[test]
    fn data_flow_query_digest_changes_with_sink_argument_position() {
        let left = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call_argument("dangerous", 0),
        );
        let right = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call_argument("dangerous", 1),
        );
        let any = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );

        assert_ne!(left.query_digest(), right.query_digest());
        assert_ne!(left.query_digest(), any.query_digest());
    }

    #[test]
    fn data_flow_forbidden_filters_found_paths_below_minimum_precision() {
        let db = data_flow_policy_db(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::SourceIntroduction,
            DataFlowStatus::Present,
            Vec::new(),
        )]);
        let mut query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        query.minimum_precision = PolicyPrecision::Exact;

        assert!(forbidden_flows(&db, query).is_empty());
    }

    #[test]
    fn data_flow_forbidden_logger_sink_uses_heuristic_precision_for_syntax_match() {
        let db = data_flow_policy_db_with_unresolved_logger_sink(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::SourceIntroduction,
            DataFlowStatus::Present,
            Vec::new(),
        )]);
        let mut query = FlowQuery::new(SourcePattern::http_request(), SinkPattern::logger());
        query.minimum_precision = PolicyPrecision::Heuristic;

        let violations = forbidden_flows(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Heuristic);
        assert_eq!(violations[0].precision(), PolicyPrecision::Heuristic);
    }

    #[test]
    fn data_flow_forbidden_call_sink_uses_syntax_label_for_internal_synthetic_target() {
        let db = data_flow_policy_db_with_internal_synthetic_target(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::SourceIntroduction,
            DataFlowStatus::Present,
            Vec::new(),
        )]);
        let mut query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        query.minimum_precision = PolicyPrecision::Unknown;

        let violations = forbidden_flows(&db, query);

        assert_eq!(violations.len(), 1);
    }

    #[test]
    fn ts_barrier_requires_every_alternative_target_to_match() {
        let mut db = data_flow_policy_db_with_barrier();
        let mut edges = db.refined_call_edges().to_vec();
        let mut other = edges
            .iter()
            .find(|e| e.site == CallSiteId(2))
            .unwrap()
            .clone();
        other.language = Language::TypeScript;
        other.base_target = None;
        other.target_function = None;
        other.synthetic_target = Some("pkg#identity".into());
        other.id = RefinedCallEdgeId(3);
        other.stable_key = crate::core::stable_key_for_test("identity");
        edges.push(other);
        db.replace_refined_call_facts(RefinedCallOutput { edges })
            .expect("valid alternatives");
        let sites = call_sites_by_id(&db);
        let matches = |barrier| barrier_matches_call_site(&db, &sites, CallSiteId(2), &barrier);
        assert!(!matches(BarrierPattern::call_any(["validate"])));
        assert!(matches(BarrierPattern::call_any([
            "validate",
            "pkg#identity"
        ])));
    }

    #[test]
    fn data_flow_forbidden_respects_barrier_call() {
        let db = data_flow_policy_db_with_barrier();
        let mut query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        query.barriers = BarrierPattern::call_any(["validate"]);

        assert!(forbidden_flows(&db, query).is_empty());
    }

    #[test]
    fn data_flow_forbidden_marks_budget_when_depth_cap_truncates() {
        let db = data_flow_policy_db_with_sink_place(
            vec![
                data_flow_edge(
                    0,
                    0,
                    1,
                    DataFlowEdgeKind::SourceIntroduction,
                    DataFlowStatus::Present,
                    Vec::new(),
                ),
                data_flow_edge(
                    1,
                    1,
                    2,
                    DataFlowEdgeKind::LocalAssignment,
                    DataFlowStatus::Present,
                    Vec::new(),
                ),
            ],
            PlaceId(2),
        );
        let mut query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        query.max_depth = 1;
        query.minimum_precision = PolicyPrecision::Unknown;

        let violations = forbidden_flows(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::BudgetExceeded);
        let diagnostic = violations[0].diagnostic("local/test", "request reaches sink");
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "budget_reason" && evidence.value == "PathDepth"
        }));
    }

    #[test]
    fn data_flow_forbidden_caps_found_plus_budget_status_to_max_paths() {
        let db = data_flow_policy_db_with_sink_place(
            vec![
                data_flow_edge(
                    0,
                    0,
                    1,
                    DataFlowEdgeKind::SourceIntroduction,
                    DataFlowStatus::Present,
                    Vec::new(),
                ),
                data_flow_edge(
                    1,
                    0,
                    2,
                    DataFlowEdgeKind::SourceIntroduction,
                    DataFlowStatus::Present,
                    Vec::new(),
                ),
                data_flow_edge(
                    2,
                    2,
                    1,
                    DataFlowEdgeKind::LocalAssignment,
                    DataFlowStatus::Present,
                    Vec::new(),
                ),
            ],
            PlaceId(1),
        );
        let mut query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        query.max_paths = 1;
        query.minimum_precision = PolicyPrecision::Unknown;

        let violations = forbidden_flows(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::BudgetExceeded);
    }

    #[test]
    fn data_flow_forbidden_returns_no_results_for_zero_path_budget() {
        let db = data_flow_policy_db(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::SourceIntroduction,
            DataFlowStatus::Present,
            Vec::new(),
        )]);
        let mut query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        query.max_paths = 0;

        assert!(forbidden_flows(&db, query).is_empty());
    }

    #[test]
    fn data_flow_forbidden_surfaces_unknown_path() {
        let db = data_flow_policy_db(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::UnknownFlow,
            DataFlowStatus::Unknown,
            Vec::new(),
        )]);

        let mut query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        query.minimum_precision = PolicyPrecision::Unknown;

        let violations = forbidden_flows(&db, query);

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Unknown);
        assert_eq!(violations[0].precision(), PolicyPrecision::Unknown);
    }

    #[test]
    fn data_flow_forbidden_surfaces_unknown_path_at_default_precision() {
        let db = data_flow_policy_db(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::UnknownFlow,
            DataFlowStatus::Unknown,
            Vec::new(),
        )]);

        let violations = forbidden_flows(
            &db,
            FlowQuery::new(
                SourcePattern::http_request(),
                SinkPattern::call("dangerous"),
            ),
        );

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].status(), PolicyStatus::Unknown);
    }

    #[test]
    fn data_flow_forbidden_returns_no_results_without_store() {
        let db = AnalysisDb::new();

        assert!(
            forbidden_flows(
                &db,
                FlowQuery::new(
                    SourcePattern::http_request(),
                    SinkPattern::call("dangerous")
                )
            )
            .is_empty()
        );
    }

    #[test]
    fn policy_query_diagnostics_include_normalized_header() {
        let db = policy_query_db(false);

        let event_query = EventPattern::call("dangerous");
        let event_digest = event_query.query_digest();
        let event = matching_events(&db, event_query)
            .pop()
            .expect("event violation")
            .diagnostic("local/test", "event");
        assert_policy_header(&event, "events.matching", &event_digest);

        let mut reach_query = ReachQuery::new(EventPattern::call("dangerous"));
        reach_query.roots = vec![EventPattern::call("main")];
        let reach_digest = reach_query.query_digest();
        let reach = forbidden_reachable(&db, reach_query)
            .pop()
            .expect("reach violation")
            .diagnostic("local/test", "reach");
        assert_policy_header(&reach, "calls.forbidden_reachable", &reach_digest);

        let control_db = policy_query_db_with_call_sequence(&["dangerous"]);
        let guard_query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        let guard_digest = guard_query.query_digest();
        let guard = missing_guards(&control_db, guard_query)
            .pop()
            .expect("guard violation")
            .diagnostic("local/test", "guard");
        assert_policy_header(&guard, "control_flow.missing_guard", &guard_digest);

        let lifecycle_db = policy_query_db_with_call_sequence(&["Begin"]);
        let lifecycle_query =
            LifecycleQuery::new(EventPattern::call("Begin"), EventPattern::call("Rollback"));
        let lifecycle_digest = lifecycle_query.query_digest();
        let lifecycle = missing_cleanup(&lifecycle_db, lifecycle_query)
            .pop()
            .expect("lifecycle violation")
            .diagnostic("local/test", "lifecycle");
        assert_policy_header(
            &lifecycle,
            "control_flow.missing_cleanup",
            &lifecycle_digest,
        );

        let flow_db = data_flow_policy_db(vec![data_flow_edge(
            0,
            0,
            1,
            DataFlowEdgeKind::SourceIntroduction,
            DataFlowStatus::Present,
            Vec::new(),
        )]);
        let flow_query = FlowQuery::new(
            SourcePattern::http_request(),
            SinkPattern::call("dangerous"),
        );
        let flow_digest = flow_query.query_digest();
        let flow = forbidden_flows(&flow_db, flow_query)
            .pop()
            .expect("flow violation")
            .diagnostic("local/test", "flow");
        assert_policy_header(&flow, "data_flow.forbidden", &flow_digest);
    }

    #[test]
    fn policy_query_results_are_sorted_and_repeatable() {
        let db = policy_query_db_with_two_matching_targets();
        let query = ReachQuery::new(EventPattern::call("dangerous"));

        let first = forbidden_reachable(&db, query.clone())
            .into_iter()
            .map(|violation| violation.stable_key())
            .collect::<Vec<_>>();
        let second = forbidden_reachable(&db, query)
            .into_iter()
            .map(|violation| violation.stable_key())
            .collect::<Vec<_>>();
        let mut sorted = first.clone();
        sorted.sort();

        assert_eq!(first, second);
        assert_eq!(first, sorted);
    }

    fn checked_error_query() -> GuardQuery {
        let mut query = GuardQuery::new(
            EventPattern::call("dangerous"),
            GuardPattern::call_any(["authorize"]),
        );
        query.require_checked_error = true;
        query
    }

    fn bound_identity_query() -> GuardQuery {
        let mut query = checked_error_query();
        query.argument_binding = Some(ArgumentBinding::new(0, 0));
        query
    }

    fn outcome_evidence(result: &PolicyResult, label: &str, value: &str) -> bool {
        result
            .evidence()
            .iter()
            .any(|(evidence_label, evidence_value)| {
                evidence_label == label && evidence_value == value
            })
    }

    /// Shape of the synthetic checked-error guard function.
    ///
    /// The default is the covered shape: guard call, error binding, `!= nil`
    /// branch whose error edge returns, then the protected call.
    #[derive(Debug, Clone, Copy)]
    struct GuardShape {
        /// A branch tests the place the guard's error was bound to.
        tests_result: bool,
        /// Nil-test recorded on that branch.
        nil_test: Option<BranchNilTest>,
        /// Another call rebinds the tested place between guard and branch.
        intervening_write: bool,
        /// The error edge falls through to the protected call's block.
        error_path_reaches_operation: bool,
        /// The guard's block dominates the protected call's block.
        guard_dominates: bool,
        /// The dominator relation has rows at all.
        dominator_rows: bool,
        /// The guard call belongs to a different function than the operation.
        guard_in_other_body: bool,
        /// An unrelated call placed in a separate enclosing function.
        outer_body_call: Option<&'static str>,
        /// How the guard's argument relates to the operation's argument.
        identity: IdentityShape,
    }

    /// Relationship between the authorized argument and the consumed argument.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum IdentityShape {
        /// Neither call records arguments.
        None,
        /// Both calls pass the same place.
        SamePlace,
        /// The operation consumes a field of the authorized place.
        ProjectionExtension,
        /// The two places are distinct and carry the given alias answer.
        Alias(AliasStatus),
        /// Distinct places with no alias row at all.
        NoAliasRow,
        /// Same place, rebound from another root between guard and operation.
        Reassigned,
    }

    impl Default for GuardShape {
        fn default() -> Self {
            Self {
                tests_result: true,
                nil_test: Some(BranchNilTest::Exhaustive { nil_on_true: false }),
                intervening_write: false,
                error_path_reaches_operation: false,
                guard_dominates: true,
                dominator_rows: true,
                guard_in_other_body: false,
                outer_body_call: None,
                identity: IdentityShape::None,
            }
        }
    }

    fn checked_error_guard_db(shape: GuardShape) -> AnalysisDb {
        const GUARD_BLOCK: BasicBlockId = BasicBlockId(1);
        const ERROR_BLOCK: BasicBlockId = BasicBlockId(2);
        const EVENT_BLOCK: BasicBlockId = BasicBlockId(3);
        const OTHER_SITE: CallSiteId = CallSiteId(9);

        let mut db = AnalysisDb::new();
        let interner = db.stable_key_interner();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() {}\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let guard_owner = if shape.guard_in_other_body {
            push_test_function(&mut db, file, "handler.func1", 2, false)
        } else {
            handler
        };
        let outer = shape
            .outer_body_call
            .map(|_| push_test_function(&mut db, file, "outer", 3, false));
        let authorize = push_test_function(&mut db, file, "authorize", 10, false);
        let dangerous = push_test_function(&mut db, file, "dangerous", 11, false);

        // MIR ids are renumbered by stable-key order, so every id is assigned in
        // push order and every stable key sorts the same way.
        let mut bodies = Vec::new();
        let mut push_body = |function: FunctionId, name: &str| {
            let id = MirBodyId(bodies.len() as u64);
            bodies.push(MirBody {
                id,
                language: Language::Go,
                file,
                function,
                package: None,
                module: None,
                owner_stable_key: interner.intern(format!("function:{name}")),
                span: Span::point(file, 1, 1),
                stable_key: interner.intern(format!("mir:body:{:05}", id.0)),
                status: MirStatus::Resolved,
            });
            id
        };
        let handler_body = push_body(handler, "handler");
        let guard_body = if shape.guard_in_other_body {
            push_body(guard_owner, "handler.func1")
        } else {
            handler_body
        };
        let outer_body = outer.map(|outer| push_body(outer, "outer"));

        let mut places = Vec::new();
        let mut push_place = |name: &str| {
            let id = PlaceId(places.len() as u64);
            places.push(PlaceFact {
                id,
                language: Language::Go,
                file: Some(file),
                function: Some(handler),
                root: PlaceRoot::Local {
                    function: handler,
                    name: name.to_string(),
                },
                projections: Vec::new(),
                stable_key: interner.intern(format!("mir:place:{:05}", id.0)),
                status: crate::analysis::places::PlaceStatus::Resolved,
            });
            id
        };
        let guard_result = push_place("guardResult");
        let error_place = push_place("err");
        let event_result = push_place("eventResult");
        let outer_result = push_place("outerResult");
        let actor = push_place("actor");
        let other = push_place("other");
        let actor_tenant = push_projection_place(&mut places, &interner, file, handler, "actor");

        let (guard_arguments, event_arguments) = match shape.identity {
            IdentityShape::None => (Vec::new(), Vec::new()),
            IdentityShape::SamePlace | IdentityShape::Reassigned => (vec![actor], vec![actor]),
            IdentityShape::ProjectionExtension => (vec![actor], vec![actor_tenant]),
            IdentityShape::Alias(_) | IdentityShape::NoAliasRow => (vec![actor], vec![other]),
        };

        let mut operations = Vec::new();
        let mut push_operation = |kind: MirOperationKind, body: MirBodyId, ordinal: u32| {
            let id = MirOpId(operations.len() as u64);
            operations.push(MirOperation {
                id,
                body,
                ordinal,
                span: Span::point(file, ordinal + 1, 1),
                kind,
                stable_key: interner.intern(format!("mir:op:{:05}", id.0)),
                status: MirStatus::Resolved,
            });
            id
        };

        let mut ordinal = 1;
        let guard_operation = push_operation(
            MirOperationKind::Call {
                site: CallSiteId(0),
                callee: MirValue::Unknown {
                    evidence: "authorize".to_string(),
                },
                arguments: Vec::new(),
                return_place: guard_result,
            },
            guard_body,
            ordinal,
        );
        ordinal += 1;

        let mut branch_operation = None;
        if shape.tests_result {
            push_operation(
                MirOperationKind::Assign {
                    place: error_place,
                    value: MirValue::Place(guard_result),
                    mode: AssignMode::DeclarationBinding,
                },
                guard_body,
                ordinal,
            );
            ordinal += 1;
            if shape.intervening_write {
                push_operation(
                    MirOperationKind::Assign {
                        place: error_place,
                        value: MirValue::CallReturn(OTHER_SITE),
                        mode: AssignMode::DeclarationBinding,
                    },
                    guard_body,
                    ordinal,
                );
                ordinal += 1;
            }
            branch_operation = Some(push_operation(
                MirOperationKind::Branch {
                    predicate: MirPredicateId(0),
                    predicate_place: Some(error_place),
                    nil_test: shape.nil_test,
                },
                guard_body,
                ordinal,
            ));
            ordinal += 1;
        }

        if shape.identity == IdentityShape::Reassigned {
            push_operation(
                MirOperationKind::Assign {
                    place: actor,
                    value: MirValue::Place(other),
                    mode: AssignMode::Overwrite,
                },
                guard_body,
                ordinal,
            );
            ordinal += 1;
        }

        let event_operation = push_operation(
            MirOperationKind::Call {
                site: CallSiteId(1),
                callee: MirValue::Unknown {
                    evidence: "dangerous".to_string(),
                },
                arguments: Vec::new(),
                return_place: event_result,
            },
            handler_body,
            ordinal,
        );
        let event_ordinal = ordinal;

        let outer_operation = outer_body.map(|outer_body| {
            push_operation(
                MirOperationKind::Call {
                    site: CallSiteId(2),
                    callee: MirValue::Unknown {
                        evidence: "withTransaction".to_string(),
                    },
                    arguments: Vec::new(),
                    return_place: outer_result,
                },
                outer_body,
                1,
            )
        });

        let mut sites = vec![
            checked_error_call_site(
                0,
                file,
                guard_owner,
                guard_body,
                guard_operation,
                "authorize",
            )
            .with_result(guard_result)
            .with_arguments(guard_arguments),
            checked_error_call_site(1, file, handler, handler_body, event_operation, "dangerous")
                .with_result(event_result)
                .with_arguments(event_arguments),
        ];
        let mut targets = vec![
            call_target(0, CallSiteId(0), guard_owner, authorize),
            call_target(1, CallSiteId(1), handler, dangerous),
        ];
        let mut refined = vec![
            refined_edge(0, CallSiteId(0), guard_owner, authorize, "authorize"),
            refined_edge(1, CallSiteId(1), handler, dangerous, "dangerous"),
        ];

        let cfg_function = CfgFunctionId(0);
        let mut cfg_nodes = vec![
            checked_error_cfg_node(
                &interner,
                0,
                cfg_function,
                guard_body,
                guard_operation,
                GUARD_BLOCK,
                1,
            ),
            checked_error_cfg_node(
                &interner,
                1,
                cfg_function,
                handler_body,
                event_operation,
                EVENT_BLOCK,
                event_ordinal,
            ),
        ];
        if let Some(branch) = branch_operation {
            cfg_nodes.push(checked_error_cfg_node(
                &interner,
                2,
                cfg_function,
                guard_body,
                branch,
                GUARD_BLOCK,
                event_ordinal - 1,
            ));
        }

        if let (Some(outer), Some(operation), Some(outer_body), Some(call)) =
            (outer, outer_operation, outer_body, shape.outer_body_call)
        {
            sites.push(checked_error_call_site(
                2, file, outer, outer_body, operation, call,
            ));
            targets.push(call_target(2, CallSiteId(2), outer, handler));
            refined.push(refined_edge(2, CallSiteId(2), outer, handler, call));
        }

        let cfg_blocks = vec![
            checked_error_block(
                &interner,
                GUARD_BLOCK,
                cfg_function,
                BasicBlockKind::Branch,
                1,
            ),
            checked_error_block(
                &interner,
                ERROR_BLOCK,
                cfg_function,
                BasicBlockKind::StraightLine,
                2,
            ),
            checked_error_block(
                &interner,
                EVENT_BLOCK,
                cfg_function,
                BasicBlockKind::Join,
                3,
            ),
        ];

        let mut cfg_edges = Vec::new();
        if shape.tests_result {
            cfg_edges.push(checked_error_edge(
                &interner,
                0,
                cfg_function,
                GUARD_BLOCK,
                ERROR_BLOCK,
                CfgEdgeKind::True,
            ));
            cfg_edges.push(checked_error_edge(
                &interner,
                1,
                cfg_function,
                GUARD_BLOCK,
                EVENT_BLOCK,
                CfgEdgeKind::False,
            ));
        } else {
            cfg_edges.push(checked_error_edge(
                &interner,
                1,
                cfg_function,
                GUARD_BLOCK,
                EVENT_BLOCK,
                CfgEdgeKind::Normal,
            ));
        }
        if shape.error_path_reaches_operation {
            cfg_edges.push(checked_error_edge(
                &interner,
                2,
                cfg_function,
                ERROR_BLOCK,
                EVENT_BLOCK,
                CfgEdgeKind::Normal,
            ));
        }

        let mut dominator_pairs = Vec::new();
        if shape.dominator_rows {
            dominator_pairs.push((ERROR_BLOCK, GUARD_BLOCK));
            if shape.guard_dominates {
                dominator_pairs.push((EVENT_BLOCK, GUARD_BLOCK));
            }
        }
        let dominators = dominator_pairs
            .into_iter()
            .enumerate()
            .map(|(index, (dominated, dominator))| DominatorFact {
                id: DominatorId(index as u64),
                cfg_function,
                view: CfgView::NormalControl,
                dominator,
                dominated,
                immediate: true,
                stable_key: interner.intern(format!("cfg:dom:{}:{}", dominated.0, dominator.0)),
                status: CfgStatus::Resolved,
                precision: CfgPrecision::ExactLowered,
            })
            .collect::<Vec<_>>();

        db.replace_semantic_mir(MirOutput {
            bodies,
            places,
            operations,
            unsupported: Vec::new(),
            ..MirOutput::default()
        })
        .expect("valid semantic MIR facts");
        db.replace_cfg_facts(CfgOutput {
            functions: vec![CfgFunctionFact {
                id: cfg_function,
                body: handler_body,
                function: handler,
                language: Language::Go,
                file,
                span: Span::point(file, 1, 1),
                entry_node: CfgNodeId(10_000),
                normal_exit_node: CfgNodeId(10_001),
                exceptional_exit_node: None,
                stable_key: interner.intern("cfg:function:handler"),
                status: CfgStatus::Resolved,
                precision: CfgPrecision::ExactLowered,
            }],
            nodes: cfg_nodes,
            blocks: cfg_blocks,
            edges: cfg_edges,
            dominators,
            ..CfgOutput::empty()
        })
        .expect("valid CFG facts");
        db.replace_call_facts(CallOutput {
            sites,
            targets,
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput { edges: refined })
            .expect("valid refined call facts");
        if let IdentityShape::Alias(status) = shape.identity {
            let interner = db.stable_key_interner();
            db.replace_type_value_alias_facts(TypeValueAliasOutput {
                aliases: AliasOutput {
                    answers: vec![AliasAnswerFact {
                        id: AliasAnswerId(0),
                        left: AliasOperand::Place(actor),
                        right: AliasOperand::Place(other),
                        status,
                        reason: AliasReason::DisjointLocals,
                        evidence: Vec::new(),
                        precision: AliasPrecision::FlowInsensitive,
                        stable_key: interner.intern("alias:answer:0"),
                    }],
                },
                ..TypeValueAliasOutput::default()
            });
        }
        db
    }

    /// A place rooted at `name` with one field projection, used for the
    /// `actor` / `actor.TenantID` prefix-extension shape.
    fn push_projection_place(
        places: &mut Vec<PlaceFact>,
        interner: &crate::core::StableKeyInterner,
        file: FileId,
        function: FunctionId,
        name: &str,
    ) -> PlaceId {
        let id = PlaceId(places.len() as u64);
        places.push(PlaceFact {
            id,
            language: Language::Go,
            file: Some(file),
            function: Some(function),
            root: PlaceRoot::Local {
                function,
                name: name.to_string(),
            },
            projections: vec![PlaceProjection::Field("TenantID".to_string())],
            stable_key: interner.intern(format!("mir:place:{:05}", id.0)),
            status: crate::analysis::places::PlaceStatus::Resolved,
        });
        id
    }

    fn checked_error_call_site(
        id: u64,
        file: FileId,
        caller: FunctionId,
        body: MirBodyId,
        operation: MirOpId,
        callee: &str,
    ) -> CallSiteFact {
        let mut site = call_site(id, file, caller, callee);
        site.body = body;
        site.operation = operation;
        site
    }

    trait WithResult {
        fn with_result(self, result: PlaceId) -> Self;
    }

    impl WithResult for CallSiteFact {
        fn with_result(mut self, result: PlaceId) -> Self {
            self.result = Some(result);
            self
        }
    }

    trait WithArguments {
        fn with_arguments(self, arguments: Vec<PlaceId>) -> Self;
    }

    impl WithArguments for CallSiteFact {
        fn with_arguments(mut self, arguments: Vec<PlaceId>) -> Self {
            self.arguments = arguments;
            self
        }
    }

    fn checked_error_cfg_node(
        interner: &crate::core::StableKeyInterner,
        id: u64,
        cfg_function: CfgFunctionId,
        body: MirBodyId,
        operation: MirOpId,
        block: BasicBlockId,
        operation_ordinal: u32,
    ) -> CfgNodeFact {
        CfgNodeFact {
            id: CfgNodeId(id),
            cfg_function,
            body,
            operation: Some(operation),
            block,
            kind: CfgNodeKind::CallSite,
            span: None,
            generated: false,
            operation_ordinal,
            stable_key: interner.intern(format!("cfg:node:{id}")),
            status: CfgStatus::Resolved,
            precision: CfgPrecision::ExactLowered,
        }
    }

    fn checked_error_block(
        interner: &crate::core::StableKeyInterner,
        id: BasicBlockId,
        cfg_function: CfgFunctionId,
        kind: BasicBlockKind,
        reverse_postorder: u32,
    ) -> BasicBlockFact {
        BasicBlockFact {
            id,
            cfg_function,
            kind,
            first_node: None,
            last_node: None,
            reachable: true,
            reverse_postorder,
            stable_key: interner.intern(format!("cfg:block:{}", id.0)),
            status: CfgStatus::Resolved,
            precision: CfgPrecision::ExactLowered,
        }
    }

    fn checked_error_edge(
        interner: &crate::core::StableKeyInterner,
        id: u64,
        cfg_function: CfgFunctionId,
        from_block: BasicBlockId,
        to_block: BasicBlockId,
        kind: CfgEdgeKind,
    ) -> CfgEdgeFact {
        CfgEdgeFact {
            id: CfgEdgeId(id),
            cfg_function,
            view: CfgView::NormalControl,
            from: CfgNodeId(id),
            to: CfgNodeId(id + 100),
            from_block,
            to_block,
            kind,
            label: None,
            stable_key: interner.intern(format!("cfg:edge:{id}")),
            status: CfgStatus::Resolved,
            precision: CfgPrecision::ExactLowered,
        }
    }

    fn has_evidence(violation: &PolicyViolation, label: &str, value: &str) -> bool {
        violation
            .diagnostic("local/test", "message")
            .evidence
            .iter()
            .any(|evidence| evidence.label == label && evidence.value == value)
    }

    fn assert_policy_header(
        diagnostic: &crate::diagnostics::Diagnostic,
        query: &str,
        digest: &str,
    ) {
        assert!(
            diagnostic
                .evidence
                .iter()
                .any(|evidence| { evidence.label == "policy_query" && evidence.value == query })
        );
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "policy_query_version"
                && evidence.value == crate::sdk::policy::POLICY_QUERY_VERSION
        }));
        assert!(
            diagnostic
                .evidence
                .iter()
                .any(|evidence| { evidence.label == "query_digest" && evidence.value == digest })
        );
        assert!(
            diagnostic.evidence.iter().any(|evidence| {
                evidence.label == "policy_status" && !evidence.value.is_empty()
            })
        );
        assert!(diagnostic.evidence.iter().any(|evidence| {
            evidence.label == "policy_precision" && !evidence.value.is_empty()
        }));
    }

    fn policy_query_db(test_root: bool) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc main() { handler() }\nfunc handler() { dangerous() }\nfunc dangerous() {}\n".to_string(),
        );
        let main = push_test_function(&mut db, file, "main", 1, test_root);
        let handler = push_test_function(&mut db, file, "handler", 2, false);
        let dangerous = push_test_function(&mut db, file, "dangerous", 3, false);

        let main_to_handler = call_site(0, file, main, "handler");
        let handler_to_dangerous = call_site(1, file, handler, "dangerous");
        db.replace_call_facts(CallOutput {
            sites: vec![main_to_handler.clone(), handler_to_dangerous.clone()],
            targets: vec![
                call_target(0, main_to_handler.id, main, handler),
                call_target(1, handler_to_dangerous.id, handler, dangerous),
            ],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![
                refined_edge(0, main_to_handler.id, main, handler, "handler"),
                refined_edge(1, handler_to_dangerous.id, handler, dangerous, "dangerous"),
            ],
        })
        .expect("valid refined call facts");

        let root_kind = if test_root {
            RootKind::Test
        } else {
            RootKind::Main
        };
        let root_span = Span::point(file, 1, 1);
        db.replace_reachability_facts(ReachabilityProviderOutput {
            roots: vec![ReachabilityRootFact {
                id: ReachabilityRootId(0),
                kind: root_kind,
                language: Language::Go,
                target_function: main,
                target_symbol: None,
                originating_entrypoint: None,
                file,
                span: root_span.clone(),
                precision: RootPrecision::ResolvedStatic,
                provenance: RootProvenance::NativeDiscovery,
                status: RootStatus::Resolved,
                provider_id: REACHABILITY_PROVIDER_ID.to_string(),
                stable_key: crate::core::stable_key_for_test(
                    &compute_reachability_root_stable_key(
                        root_kind,
                        Language::Go,
                        "main.main",
                        "src/main.go",
                        &root_span,
                    ),
                ),
            }],
        })
        .expect("valid reachability facts");
        db
    }

    fn policy_query_db_with_syntax_function_call(call: &str) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.ts"),
            "src/main.ts".to_string(),
            "export function handler() { client.dangerous(); }\n".to_string(),
        );
        db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            "handler".to_string(),
            Span::point(file, 1, 1),
            Language::TypeScript,
            false,
            true,
            1,
            vec![call.to_string()],
        ));
        db
    }

    fn policy_query_db_with_syntax_label_resolved_to_different_target() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc main() { dangerous() }\nfunc safeTarget() {}\n".to_string(),
        );
        let main = push_test_function(&mut db, file, "main", 1, false);
        let safe = push_test_function(&mut db, file, "safeTarget", 2, false);
        let site = call_site(0, file, main, "dangerous");

        db.replace_call_facts(CallOutput {
            sites: vec![site.clone()],
            targets: vec![call_target(0, site.id, main, safe)],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![refined_edge(0, site.id, main, safe, "safeTarget")],
        })
        .expect("valid refined call facts");
        db
    }

    fn policy_query_db_with_internal_synthetic_target() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc main() { dangerous() }\n".to_string(),
        );
        let main = push_test_function(&mut db, file, "main", 1, false);
        let mut site = call_site(0, file, main, "dangerous");
        site.status = CallTargetStatus::BudgetExceeded;
        site.precision = CallPrecision::Unknown;
        let mut edge = unresolved_refined_edge(0, site.id, main, "dangerous");
        edge.status = CallTargetStatus::BudgetExceeded;
        edge.synthetic_target = Some("ts-js:points-to-budget:1".to_string());

        db.replace_call_facts(CallOutput {
            sites: vec![site],
            targets: Vec::new(),
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput { edges: vec![edge] })
            .expect("valid refined call facts");
        db
    }

    #[test]
    fn call_graph_serves_an_ambiguous_exact_answer_as_conservative() {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc main() { run() }\nfunc run() {}\n".to_string(),
        );
        let main = push_test_function(&mut db, file, "main", 1, false);
        let run = push_test_function(&mut db, file, "run", 2, false);
        let site = call_site(0, file, main, "run");
        db.replace_call_facts(CallOutput {
            sites: vec![site.clone()],
            targets: Vec::new(),
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        let mut edge = refined_edge(0, site.id, main, run, "run");
        edge.base_target = None;
        edge.status = CallTargetStatus::Ambiguous;
        edge.precision = CallPrecision::Exact;
        db.replace_refined_call_facts(RefinedCallOutput { edges: vec![edge] })
            .expect("valid refined call facts");

        let index = db.call_graph_index();
        let served = index.by_caller[&main]
            .iter()
            .map(|&edge| {
                let edge = index.edge(&db, edge);
                (edge.function, edge.precision)
            })
            .collect::<Vec<_>>();
        assert_eq!(served, [(Some(run), CallPrecision::Conservative)]);
    }

    fn policy_query_db_with_unresolved_target() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc main() { handler() }\nfunc handler() { dangerous() }\n".to_string(),
        );
        let main = push_test_function(&mut db, file, "main", 1, false);
        let handler = push_test_function(&mut db, file, "handler", 2, false);

        let main_to_handler = call_site(0, file, main, "handler");
        let mut unresolved = call_site(1, file, handler, "dangerous");
        unresolved.status = CallTargetStatus::Unresolved;
        unresolved.precision = CallPrecision::Unknown;
        db.replace_call_facts(CallOutput {
            sites: vec![main_to_handler.clone(), unresolved.clone()],
            targets: vec![call_target(0, main_to_handler.id, main, handler)],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![
                refined_edge(0, main_to_handler.id, main, handler, "handler"),
                unresolved_refined_edge(1, unresolved.id, handler, "dangerous"),
            ],
        })
        .expect("valid refined call facts");

        let root_span = Span::point(file, 1, 1);
        db.replace_reachability_facts(ReachabilityProviderOutput {
            roots: vec![ReachabilityRootFact {
                id: ReachabilityRootId(0),
                kind: RootKind::Main,
                language: Language::Go,
                target_function: main,
                target_symbol: None,
                originating_entrypoint: None,
                file,
                span: root_span.clone(),
                precision: RootPrecision::ResolvedStatic,
                provenance: RootProvenance::NativeDiscovery,
                status: RootStatus::Resolved,
                provider_id: REACHABILITY_PROVIDER_ID.to_string(),
                stable_key: crate::core::stable_key_for_test(
                    &compute_reachability_root_stable_key(
                        RootKind::Main,
                        Language::Go,
                        "main.main",
                        "src/main.go",
                        &root_span,
                    ),
                ),
            }],
        })
        .expect("valid reachability facts");
        db
    }

    fn policy_query_db_with_two_matching_targets() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc main() { dangerous(); dangerous() }\nfunc dangerousA() {}\nfunc dangerousB() {}\n".to_string(),
        );
        let main = push_test_function(&mut db, file, "main", 1, false);
        let dangerous_a = push_test_function(&mut db, file, "dangerous", 2, false);
        let dangerous_b = push_test_function(&mut db, file, "dangerous", 3, false);

        let first = call_site(0, file, main, "dangerous");
        let second = call_site(1, file, main, "dangerous");
        db.replace_call_facts(CallOutput {
            sites: vec![first.clone(), second.clone()],
            targets: vec![
                call_target(0, first.id, main, dangerous_a),
                call_target(1, second.id, main, dangerous_b),
            ],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![
                refined_edge(0, first.id, main, dangerous_a, "dangerousA"),
                refined_edge(1, second.id, main, dangerous_b, "dangerousB"),
            ],
        })
        .expect("valid refined call facts");

        let root_span = Span::point(file, 1, 1);
        db.replace_reachability_facts(ReachabilityProviderOutput {
            roots: vec![ReachabilityRootFact {
                id: ReachabilityRootId(0),
                kind: RootKind::Main,
                language: Language::Go,
                target_function: main,
                target_symbol: None,
                originating_entrypoint: None,
                file,
                span: root_span.clone(),
                precision: RootPrecision::ResolvedStatic,
                provenance: RootProvenance::NativeDiscovery,
                status: RootStatus::Resolved,
                provider_id: REACHABILITY_PROVIDER_ID.to_string(),
                stable_key: crate::core::stable_key_for_test(
                    &compute_reachability_root_stable_key(
                        RootKind::Main,
                        Language::Go,
                        "main.main",
                        "src/main.go",
                        &root_span,
                    ),
                ),
            }],
        })
        .expect("valid reachability facts");
        db
    }

    fn policy_query_db_with_call_sequence(callees: &[&str]) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() {}\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let mut sites = Vec::new();
        let mut targets = Vec::new();
        let mut edges = Vec::new();

        for (index, callee) in callees.iter().enumerate() {
            let id = index as u64;
            let callee_function =
                push_test_function(&mut db, file, callee, index as u32 + 10, false);
            let site = call_site(id, file, handler, callee);
            targets.push(call_target(id, site.id, handler, callee_function));
            edges.push(refined_edge(id, site.id, handler, callee_function, callee));
            sites.push(site);
        }

        db.replace_call_facts(CallOutput {
            sites,
            targets,
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput { edges })
            .expect("valid refined call facts");
        db
    }

    fn policy_query_db_with_mir_ordered_call_sequence(callees: &[(&str, u32)]) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let interner = db.stable_key_interner();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() {}\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let mut sites = Vec::new();
        let mut targets = Vec::new();
        let mut edges = Vec::new();
        let mut operations = Vec::new();

        for (index, (callee, operation_ordinal)) in callees.iter().enumerate() {
            let id = index as u64;
            let operation = MirOpId(id);
            let callee_function =
                push_test_function(&mut db, file, callee, index as u32 + 10, false);
            let site = call_site(id, file, handler, callee);
            targets.push(call_target(id, site.id, handler, callee_function));
            edges.push(refined_edge(id, site.id, handler, callee_function, callee));
            operations.push(mir_operation(
                &interner,
                operation,
                MirBodyId(handler.0),
                *operation_ordinal,
                file,
            ));
            sites.push(site);
        }

        db.replace_semantic_mir(MirOutput {
            bodies: vec![mir_body(&interner, file, handler)],
            places: Vec::new(),
            operations,
            unsupported: Vec::new(),
            ..MirOutput::default()
        })
        .expect("valid semantic MIR facts");
        db.replace_call_facts(CallOutput {
            sites,
            targets,
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput { edges })
            .expect("valid refined call facts");
        db
    }

    /// One call in a synthetic CFG-placed sequence.
    #[derive(Debug, Clone, Copy)]
    struct CfgCall<'a> {
        callee: &'a str,
        mir_ordinal: u32,
        cfg_ordinal: u32,
        /// When false the call keeps its MIR operation but gets no CFG node, so
        /// the query cannot map it to a basic block.
        placed: bool,
    }

    impl<'a> CfgCall<'a> {
        fn new(callee: &'a str, mir_ordinal: u32, cfg_ordinal: u32) -> Self {
            Self {
                callee,
                mir_ordinal,
                cfg_ordinal,
                placed: true,
            }
        }

        fn unplaced(mut self) -> Self {
            self.placed = false;
            self
        }
    }

    fn policy_query_db_with_cfg_ordered_call_sequence(callees: &[(&str, u32, u32)]) -> AnalysisDb {
        let calls = callees
            .iter()
            .map(|(callee, mir_ordinal, cfg_ordinal)| {
                CfgCall::new(callee, *mir_ordinal, *cfg_ordinal)
            })
            .collect::<Vec<_>>();
        policy_query_db_with_cfg_calls(&calls, &[])
    }

    /// Builds a single-function DB whose calls sit in distinct basic blocks.
    ///
    /// `dominators` are `(dominated, dominator)` block pairs; an empty list
    /// leaves the relation unestablished, which is the shape the fail-open
    /// fallback used to read as coverage.
    fn policy_query_db_with_cfg_calls(
        calls: &[CfgCall<'_>],
        dominators: &[(u64, u64)],
    ) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let interner = db.stable_key_interner();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() {}\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let body = MirBodyId(handler.0);
        let cfg_function = CfgFunctionId(handler.0);
        let mut sites = Vec::new();
        let mut targets = Vec::new();
        let mut edges = Vec::new();
        let mut operations = Vec::new();
        let mut cfg_nodes = Vec::new();
        let mut cfg_blocks = Vec::new();

        for (index, call) in calls.iter().enumerate() {
            let CfgCall {
                callee,
                mir_ordinal,
                cfg_ordinal,
                placed,
            } = *call;
            let id = index as u64;
            let operation = MirOpId(id);
            let block = BasicBlockId(id + 1);
            let cfg_node = CfgNodeId(id + 1);
            let callee_function =
                push_test_function(&mut db, file, callee, index as u32 + 10, false);
            let site = call_site(id, file, handler, callee);
            targets.push(call_target(id, site.id, handler, callee_function));
            edges.push(refined_edge(id, site.id, handler, callee_function, callee));
            operations.push(mir_operation(&interner, operation, body, mir_ordinal, file));
            if placed {
                cfg_nodes.push(CfgNodeFact {
                    id: cfg_node,
                    cfg_function,
                    body,
                    operation: Some(operation),
                    block,
                    kind: CfgNodeKind::CallSite,
                    span: Some(site.span.clone()),
                    generated: false,
                    operation_ordinal: cfg_ordinal,
                    stable_key: interner.intern(format!("cfg:node:{id}:{callee}")),
                    status: CfgStatus::Resolved,
                    precision: CfgPrecision::ExactLowered,
                });
                cfg_blocks.push(BasicBlockFact {
                    id: block,
                    cfg_function,
                    kind: BasicBlockKind::StraightLine,
                    first_node: Some(cfg_node),
                    last_node: Some(cfg_node),
                    reachable: true,
                    reverse_postorder: cfg_ordinal,
                    stable_key: interner.intern(format!("cfg:block:{id}:{callee}")),
                    status: CfgStatus::Resolved,
                    precision: CfgPrecision::ExactLowered,
                });
            }
            sites.push(site);
        }

        let dominator_facts = dominators
            .iter()
            .enumerate()
            .map(|(index, (dominated, dominator))| DominatorFact {
                id: DominatorId(index as u64),
                cfg_function,
                view: CfgView::NormalControl,
                dominator: BasicBlockId(*dominator),
                dominated: BasicBlockId(*dominated),
                immediate: true,
                stable_key: interner.intern(format!("cfg:dom:{dominated}:{dominator}")),
                status: CfgStatus::Resolved,
                precision: CfgPrecision::ExactLowered,
            })
            .collect::<Vec<_>>();
        let postdominator_facts = dominators
            .iter()
            .enumerate()
            .map(|(index, (dominated, dominator))| PostDominatorFact {
                id: PostDominatorId(index as u64),
                cfg_function,
                view: CfgView::NormalControl,
                postdominator: BasicBlockId(*dominator),
                postdominated: BasicBlockId(*dominated),
                immediate: true,
                stable_key: interner.intern(format!("cfg:pdom:{dominated}:{dominator}")),
                status: CfgStatus::Resolved,
                precision: CfgPrecision::ExactLowered,
            })
            .collect::<Vec<_>>();

        db.replace_semantic_mir(MirOutput {
            bodies: vec![mir_body(&interner, file, handler)],
            places: Vec::new(),
            operations,
            unsupported: Vec::new(),
            ..MirOutput::default()
        })
        .expect("valid semantic MIR facts");
        db.replace_cfg_facts(CfgOutput {
            functions: vec![CfgFunctionFact {
                id: cfg_function,
                body,
                function: handler,
                language: Language::Go,
                file,
                span: Span::point(file, 1, 1),
                entry_node: CfgNodeId(10_000),
                normal_exit_node: CfgNodeId(10_001),
                exceptional_exit_node: None,
                stable_key: interner.intern("cfg:function:handler"),
                status: CfgStatus::Resolved,
                precision: CfgPrecision::ExactLowered,
            }],
            nodes: cfg_nodes,
            blocks: cfg_blocks,
            dominators: dominator_facts,
            postdominators: postdominator_facts,
            ..CfgOutput::empty()
        })
        .expect("valid CFG facts");
        db.replace_call_facts(CallOutput {
            sites,
            targets,
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput { edges })
            .expect("valid refined call facts");
        db
    }

    fn data_flow_policy_db(edges: Vec<DataFlowEdgeFact>) -> AnalysisDb {
        data_flow_policy_db_with_sink_place(edges, PlaceId(1))
    }

    fn data_flow_policy_db_with_unresolved_logger_sink(edges: Vec<DataFlowEdgeFact>) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() { log(input) }\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let site = call_site_with_args(1, file, handler, "log", vec![PlaceId(1)]);
        let site_id = site.id;

        db.replace_call_facts(CallOutput {
            sites: vec![site],
            targets: Vec::new(),
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![unresolved_refined_edge(1, site_id, handler, "log")],
        })
        .expect("valid refined call facts");
        db.replace_data_flow_facts(DataFlowOutput {
            nodes: data_flow_nodes(file, handler),
            edges,
            models: vec![source_model()],
            budgets: Vec::new(),
        })
        .expect("valid data-flow facts");
        db
    }

    fn data_flow_policy_db_with_internal_synthetic_target(
        edges: Vec<DataFlowEdgeFact>,
    ) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() { dangerous(input) }\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let site = call_site_with_args(1, file, handler, "dangerous", vec![PlaceId(1)]);
        let mut edge = unresolved_refined_edge(1, site.id, handler, "dangerous");
        edge.synthetic_target = Some("ts-js:callable-place:1".to_string());

        db.replace_call_facts(CallOutput {
            sites: vec![site],
            targets: Vec::new(),
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput { edges: vec![edge] })
            .expect("valid refined call facts");
        db.replace_data_flow_facts(DataFlowOutput {
            nodes: data_flow_nodes(file, handler),
            edges,
            models: vec![source_model()],
            budgets: Vec::new(),
        })
        .expect("valid data-flow facts");
        db
    }

    fn data_flow_policy_db_with_sink_place(
        edges: Vec<DataFlowEdgeFact>,
        sink_place: PlaceId,
    ) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() { dangerous(input) }\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let dangerous = push_test_function(&mut db, file, "dangerous", 2, false);
        let site = call_site_with_args(1, file, handler, "dangerous", vec![sink_place]);

        db.replace_call_facts(CallOutput {
            sites: vec![site.clone()],
            targets: vec![call_target(1, site.id, handler, dangerous)],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![refined_edge(1, site.id, handler, dangerous, "dangerous")],
        })
        .expect("valid refined call facts");
        db.replace_data_flow_facts(DataFlowOutput {
            nodes: data_flow_nodes(file, handler),
            edges,
            models: vec![source_model()],
            budgets: Vec::new(),
        })
        .expect("valid data-flow facts");
        db
    }

    /// One `dangerous` call whose second argument carries the tainted place, so
    /// a positional sink pattern can be checked against both positions.
    fn data_flow_policy_db_with_two_sink_arguments() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() { dangerous(other, input) }\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let dangerous = push_test_function(&mut db, file, "dangerous", 2, false);
        let site = call_site_with_args(1, file, handler, "dangerous", vec![PlaceId(2), PlaceId(1)]);

        db.replace_call_facts(CallOutput {
            sites: vec![site.clone()],
            targets: vec![call_target(1, site.id, handler, dangerous)],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![refined_edge(1, site.id, handler, dangerous, "dangerous")],
        })
        .expect("valid refined call facts");
        db.replace_data_flow_facts(DataFlowOutput {
            nodes: data_flow_nodes(file, handler),
            edges: vec![data_flow_edge(
                0,
                0,
                1,
                DataFlowEdgeKind::SourceIntroduction,
                DataFlowStatus::Present,
                Vec::new(),
            )],
            models: vec![source_model()],
            budgets: Vec::new(),
        })
        .expect("valid data-flow facts");
        db
    }

    fn data_flow_policy_db_with_two_sink_sites_same_place() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() { dangerous(input); dangerous(input) }\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let dangerous = push_test_function(&mut db, file, "dangerous", 2, false);
        let first_site = call_site_with_args(1, file, handler, "dangerous", vec![PlaceId(1)]);
        let second_site = call_site_with_args(2, file, handler, "dangerous", vec![PlaceId(1)]);

        db.replace_call_facts(CallOutput {
            sites: vec![first_site.clone(), second_site.clone()],
            targets: vec![
                call_target(1, first_site.id, handler, dangerous),
                call_target(2, second_site.id, handler, dangerous),
            ],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![
                refined_edge(1, first_site.id, handler, dangerous, "dangerous"),
                refined_edge(2, second_site.id, handler, dangerous, "dangerous"),
            ],
        })
        .expect("valid refined call facts");
        db.replace_data_flow_facts(DataFlowOutput {
            nodes: data_flow_nodes(file, handler),
            edges: vec![data_flow_edge(
                0,
                0,
                1,
                DataFlowEdgeKind::SourceIntroduction,
                DataFlowStatus::Present,
                Vec::new(),
            )],
            models: vec![source_model()],
            budgets: Vec::new(),
        })
        .expect("valid data-flow facts");
        db
    }

    fn data_flow_policy_db_with_barrier() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/main.go"),
            "src/main.go".to_string(),
            "package main\nfunc handler() { dangerous(validate(input)) }\n".to_string(),
        );
        let handler = push_test_function(&mut db, file, "handler", 1, false);
        let dangerous = push_test_function(&mut db, file, "dangerous", 2, false);
        let validate = push_test_function(&mut db, file, "validate", 3, false);
        let dangerous_site = call_site_with_args(1, file, handler, "dangerous", vec![PlaceId(2)]);
        let validate_site = call_site_with_args(2, file, handler, "validate", vec![PlaceId(1)]);

        db.replace_call_facts(CallOutput {
            sites: vec![dangerous_site.clone(), validate_site.clone()],
            targets: vec![
                call_target(1, dangerous_site.id, handler, dangerous),
                call_target(2, validate_site.id, handler, validate),
            ],
            unresolved: Vec::new(),
        })
        .expect("valid call facts");
        db.replace_refined_call_facts(RefinedCallOutput {
            edges: vec![
                refined_edge(1, dangerous_site.id, handler, dangerous, "dangerous"),
                refined_edge(2, validate_site.id, handler, validate, "validate"),
            ],
        })
        .expect("valid refined call facts");
        let mut sanitizer_edge = data_flow_edge(
            1,
            1,
            2,
            DataFlowEdgeKind::CallArgumentToReturn,
            DataFlowStatus::Present,
            Vec::new(),
        );
        sanitizer_edge.call_site = Some(validate_site.id);
        db.replace_data_flow_facts(DataFlowOutput {
            nodes: data_flow_nodes(file, handler),
            edges: vec![
                data_flow_edge(
                    0,
                    0,
                    1,
                    DataFlowEdgeKind::SourceIntroduction,
                    DataFlowStatus::Present,
                    Vec::new(),
                ),
                sanitizer_edge,
            ],
            models: vec![source_model()],
            budgets: Vec::new(),
        })
        .expect("valid data-flow facts");
        db
    }

    fn data_flow_nodes(file: FileId, function: FunctionId) -> Vec<DataFlowNodeFact> {
        vec![
            DataFlowNodeFact {
                id: DataFlowNodeId(0),
                kind: DataFlowNodeKind::Source,
                language: Language::Go,
                file: Some(file),
                function: Some(function),
                body: None,
                operation: None,
                cfg_node: None,
                place: None,
                symbol: None,
                reference: None,
                call_site: None,
                model: Some(DataFlowModelId(0)),
                span: Some(Span::point(file, 1, 1)),
                stable_key: crate::core::stable_key_for_test("node:source"),
            },
            data_flow_place_node(1, file, function, PlaceId(1)),
            data_flow_place_node(2, file, function, PlaceId(2)),
        ]
    }

    fn data_flow_place_node(
        id: u64,
        file: FileId,
        function: FunctionId,
        place: PlaceId,
    ) -> DataFlowNodeFact {
        DataFlowNodeFact {
            id: DataFlowNodeId(id),
            kind: DataFlowNodeKind::Place,
            language: Language::Go,
            file: Some(file),
            function: Some(function),
            body: None,
            operation: None,
            cfg_node: None,
            place: Some(place),
            symbol: None,
            reference: None,
            call_site: None,
            model: None,
            span: Some(Span::point(file, id as u32 + 1, 1)),
            stable_key: crate::core::stable_key_for_test(&format!("node:place:{id}")),
        }
    }

    fn source_model() -> DataFlowModelFact {
        DataFlowModelFact {
            id: DataFlowModelId(0),
            kind: DataFlowModelKind::Source,
            language: Language::Go,
            provider_id: "test".to_string(),
            model_id: Some("QueryString".to_string()),
            source_stable_key: Some("trust-boundary:test".to_string()),
            status: DataFlowStatus::Present,
            precision: DataFlowPrecision::SetupAware,
            validation: DataFlowValidation::ReferentiallyValidated,
            confidence: DataFlowConfidence::High,
            provenance: DataFlowProvenance::Native,
            evidence: vec!["trust_boundary".to_string()],
            payload_labels: vec!["source_kind=QueryString".to_string()],
            stable_key: crate::core::stable_key_for_test("model:source"),
        }
    }

    fn data_flow_edge(
        id: u64,
        from: u64,
        to: u64,
        kind: DataFlowEdgeKind,
        status: DataFlowStatus,
        evidence: Vec<String>,
    ) -> DataFlowEdgeFact {
        DataFlowEdgeFact {
            id: DataFlowEdgeId(id),
            from: DataFlowNodeId(from),
            to: DataFlowNodeId(to),
            kind,
            algorithm: DataFlowAlgorithm::LocalMir,
            status,
            precision: if status == DataFlowStatus::Present {
                match kind {
                    DataFlowEdgeKind::LocalBinding
                    | DataFlowEdgeKind::LocalAssignment
                    | DataFlowEdgeKind::LocalUse
                    | DataFlowEdgeKind::LocalRead
                    | DataFlowEdgeKind::LocalWrite => DataFlowPrecision::Syntax,
                    _ => DataFlowPrecision::SetupAware,
                }
            } else {
                DataFlowPrecision::Unknown
            },
            validation: DataFlowValidation::Native,
            confidence: if status == DataFlowStatus::Present {
                DataFlowConfidence::High
            } else {
                DataFlowConfidence::Low
            },
            provenance: DataFlowProvenance::Native,
            call_site: None,
            call_target: None,
            refined_call: None,
            model: None,
            budget: None,
            evidence,
            input_stable_keys: Vec::new(),
            stable_key: crate::core::stable_key_for_test(&format!(
                "edge:{id}:{from}:{to}:{status:?}"
            )),
        }
    }

    fn mir_body(
        interner: &crate::core::StableKeyInterner,
        file: FileId,
        function: FunctionId,
    ) -> MirBody {
        MirBody {
            id: MirBodyId(function.0),
            language: Language::Go,
            file,
            function,
            package: None,
            module: None,
            owner_stable_key: interner.intern("function:handler".to_string()),
            span: Span::point(file, 1, 1),
            stable_key: interner.intern("mir:body:handler".to_string()),
            status: MirStatus::Resolved,
        }
    }

    fn mir_operation(
        interner: &crate::core::StableKeyInterner,
        operation: MirOpId,
        body: MirBodyId,
        ordinal: u32,
        file: FileId,
    ) -> MirOperation {
        MirOperation {
            id: operation,
            body,
            ordinal,
            span: Span::point(file, ordinal + 1, 1),
            kind: MirOperationKind::Branch {
                predicate: MirPredicateId(operation.0),
                predicate_place: None,
                nil_test: None,
            },
            stable_key: interner.intern(format!("mir:op:{:05}", operation.0)),
            status: MirStatus::Resolved,
        }
    }

    fn push_test_function(
        db: &mut AnalysisDb,
        file: FileId,
        name: &str,
        line: u32,
        is_test: bool,
    ) -> FunctionId {
        db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            name.to_string(),
            Span::point(file, line, 1),
            Language::Go,
            is_test,
            false,
            1,
            Vec::new(),
        ))
    }

    fn call_site(id: u64, file: FileId, caller: FunctionId, callee: &str) -> CallSiteFact {
        CallSiteFact {
            id: CallSiteId(id),
            language: Language::Go,
            file,
            caller,
            owner_symbol: None,
            body: MirBodyId(caller.0),
            operation: MirOpId(id),
            span: Span::point(file, id as u32 + 1, 1),
            kind: CallSyntaxKind::Function,
            callee: CallCallee::Identifier {
                reference: None,
                name: callee.to_string(),
            },
            receiver: None,
            arguments: Vec::new(),
            result: None,
            status: CallTargetStatus::Resolved,
            precision: CallPrecision::Exact,
            in_throw: false,
            stable_key: crate::core::StableKeyId(id as u32),
        }
    }

    fn call_site_with_args(
        id: u64,
        file: FileId,
        caller: FunctionId,
        callee: &str,
        arguments: Vec<PlaceId>,
    ) -> CallSiteFact {
        let mut site = call_site(id, file, caller, callee);
        site.arguments = arguments;
        site
    }

    fn call_target(
        id: u64,
        site: CallSiteId,
        caller: FunctionId,
        callee: FunctionId,
    ) -> CallTargetFact {
        CallTargetFact {
            id: CallTargetId(id),
            site,
            caller,
            target_function: Some(callee),
            target_symbol: None,
            synthetic_target: None,
            edge_kind: CallEdgeKind::Direct,
            algorithm: CallAlgorithm::DirectReference,
            status: CallTargetStatus::Resolved,
            reason: None,
            provenance: CallProvenance::NativeDirect,
            precision: CallPrecision::SetupAware,
            stable_key: crate::core::StableKeyId(id as u32),
        }
    }

    fn refined_edge(
        id: u64,
        site: CallSiteId,
        caller: FunctionId,
        callee: FunctionId,
        label: &str,
    ) -> RefinedCallEdgeFact {
        RefinedCallEdgeFact {
            id: RefinedCallEdgeId(id),
            site,
            base_target: Some(CallTargetId(id)),
            caller,
            target_function: Some(callee),
            target_symbol: None,
            synthetic_target: None,
            language: Language::Go,
            edge_kind: CallEdgeKind::Direct,
            algorithm: CallAlgorithm::DirectReference,
            tier: RefinedCallTier::DirectOnly,
            status: CallTargetStatus::Resolved,
            reason: None::<UnresolvedCallReason>,
            provenance: CallProvenance::NativeDirect,
            precision: CallPrecision::SetupAware,
            validation: RefinedCallValidation::Native,
            confidence: RefinedCallConfidence::High,
            evidence: Vec::new(),
            input_stable_keys: Vec::new(),
            stable_key: crate::core::stable_key_for_test(&format!("refined:{id}:{label}")),
            assumptions: Vec::new(),
        }
    }

    fn unresolved_refined_edge(
        id: u64,
        site: CallSiteId,
        caller: FunctionId,
        label: &str,
    ) -> RefinedCallEdgeFact {
        RefinedCallEdgeFact {
            id: RefinedCallEdgeId(id),
            site,
            base_target: None,
            caller,
            target_function: None,
            target_symbol: None,
            synthetic_target: None,
            language: Language::Go,
            edge_kind: CallEdgeKind::Unknown,
            algorithm: CallAlgorithm::Unsupported,
            tier: RefinedCallTier::DirectOnly,
            status: CallTargetStatus::Unresolved,
            reason: Some(UnresolvedCallReason::UnknownCallee),
            provenance: CallProvenance::NativeDirect,
            precision: CallPrecision::Unknown,
            validation: RefinedCallValidation::Native,
            confidence: RefinedCallConfidence::High,
            evidence: Vec::new(),
            input_stable_keys: Vec::new(),
            stable_key: crate::core::stable_key_for_test(&format!(
                "refined:{id}:{label}:unresolved"
            )),
            assumptions: Vec::new(),
        }
    }
}
