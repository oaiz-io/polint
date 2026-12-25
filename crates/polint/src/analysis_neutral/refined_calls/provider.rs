use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::analysis_api::{
    CacheStats, Digest, DigestKind, InputComponent, InputSnapshot, ProviderExecution,
    ProviderFailureReason, ProviderFailureStage,
};
use crate::analysis_api::{
    FactFamily, FactRef, FunctionFact, ProviderManifest, stable_key_from_parts,
    stable_key_text_from_parts,
};
use crate::analysis_neutral::calls::facts::{
    CallAlgorithm, CallEdgeKind, CallPrecision, CallProvenance, CallSiteFact, CallSyntaxKind,
    CallTargetFact, CallTargetStatus, ClaimTier, UnresolvedCallReason,
};
use crate::analysis_neutral::points_to::facts::{PointsToPrecision, PointsToStatus};
use crate::analysis_neutral::points_to::tiers::{Assumption, EdgeClaim, Inflow};
use crate::analysis_neutral::refined_calls::cache_key::{
    refined_calls_provider_parameter_digest, refined_calls_provider_parameter_digest_for_snapshot,
};
use crate::analysis_neutral::refined_calls::facts::{
    RefinedCallConfidence, RefinedCallEdgeFact, RefinedCallTier, RefinedCallValidation,
};
use crate::analysis_neutral::refined_calls::store::RefinedCallOutput;
use crate::analysis_neutral::semantic_graph::constraints::ConstraintKind;
use crate::analysis_neutral::semantic_graph::facts::NodeKind;
use crate::analysis_neutral::solver::facts::DerivedEdgeFact;
use crate::internal_core::{
    Diagnostic, DiagnosticRange, FileId, FunctionId, Language, Span, StableKeyId,
    StableKeyInterner, SymbolId,
};

use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::ids::CallSiteId;

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoSemanticFunctionInput {
    pub qualified: String,
    pub name: String,
    pub file: Option<FileId>,
    pub span: Option<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoSemanticCallsiteInput {
    pub stable_key: StableKeyId,
    pub caller: String,
    pub file: Option<FileId>,
    pub span: Option<Span>,
}

pub use crate::analysis_neutral::refined_calls::ts_types::{
    TsTypeCalleeInput, TsTypeCallsiteInput, TsTypeDeclarationKind, TsTypeDispatchKind,
    TsTypeFileDensityInput, TsTypeFunctionInput, TsTypeJoinReport, TsTypeReceiverShape,
    TsTypeSiteStatus,
};

pub const REFINED_CALLS_PROVIDER_ID: &str = "polint.refined_calls";

#[derive(Debug, Clone, Default)]
pub struct RefinedCallsProviderOutput {
    pub diagnostics: Vec<Diagnostic>,
    pub cache_stats: CacheStats,
    pub output_digest: Option<Digest>,
    pub execution: ProviderExecution,
}

#[allow(clippy::too_many_arguments)]
pub fn derive_refined_calls_with_cache_stats(
    db: &mut (impl AnalysisHost + Sync),
    input_snapshot: &InputSnapshot,
    manifest: &ProviderManifest,
    calls_output_digest: Digest,
    entrypoints_output_digest: Digest,
    direct_summaries_output_digest: Digest,
    type_value_alias_output_digest: Digest,
    extensions_output_digest: Digest,
    solver_output_digest: Digest,
    go_semantic_functions: &[GoSemanticFunctionInput],
    go_semantic_callsites: &[GoSemanticCallsiteInput],
    ts_type_callsites: &[TsTypeCallsiteInput],
    ts_type_callees: &[TsTypeCalleeInput],
    ts_type_functions: &[TsTypeFunctionInput],
    ts_type_file_densities: &[TsTypeFileDensityInput],
) -> RefinedCallsProviderOutput {
    let mut started = std::time::Instant::now();
    let mut checkpoint = |step: &'static str| {
        tracing::debug!(target: "polint::kernel::stage", provider = REFINED_CALLS_PROVIDER_ID, step, elapsed_ms = started.elapsed().as_millis() as u64, "provider step");
        started = std::time::Instant::now();
    };
    // How many edges each tier adds, and how many of those are Go's, so a
    // stage log can say which tiers a scan actually depends on.
    let mut tier_edges_seen = 0_usize;
    let mut tier_edges = |tier: &'static str, edges: &[RefinedCallEdgeFact]| {
        let added = &edges[tier_edges_seen.min(edges.len())..];
        tracing::debug!(
            target: "polint::kernel::stage",
            provider = REFINED_CALLS_PROVIDER_ID,
            tier,
            added = added.len(),
            go = added.iter().filter(|edge| edge.language == Language::Go).count(),
            go_resolved = added
                .iter()
                .filter(|edge| {
                    edge.language == Language::Go && edge.status == CallTargetStatus::Resolved
                })
                .count(),
            "refined tier edges"
        );
        tier_edges_seen = edges.len();
    };
    let interner_handle = db.stable_key_interner();
    let interner = &interner_handle;
    debug_assert_eq!(manifest.id, REFINED_CALLS_PROVIDER_ID);
    let mut output = RefinedCallOutput::empty();
    let call_sites = db
        .call_sites()
        .iter()
        .map(|site| {
            (
                site.id,
                (
                    site.language,
                    db.resolve_stable_key(site.stable_key).to_string(),
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    for target in db.call_targets() {
        let Some((language, site_key)) = call_sites.get(&target.site) else {
            return failed_provider_output(format!(
                "dangling call site {:?} for call target {:?}",
                target.site, target.id
            ));
        };
        let base_target_key = db
            .metadata_for(FactRef::new(FactFamily::CallTarget, target.id.0))
            .map(|metadata| db.resolve_stable_key(metadata.stable_key).to_string())
            .unwrap_or_else(|| interner.resolve(target.stable_key).to_string());
        output.edges.push(refined_edge_from_base_target(
            interner,
            target,
            crate::analysis_neutral::ids::RefinedCallEdgeId(0),
            RefinedCallTier::DirectOnly,
            *language,
            base_target_key,
            site_key,
        ));
    }
    checkpoint("base_targets");
    tier_edges("base_targets", &output.edges);
    output.edges.extend(
        crate::analysis_neutral::refined_calls::framework::derive_framework_refinements(db).edges,
    );
    checkpoint("framework");
    tier_edges("framework", &output.edges);
    output
        .edges
        .extend(crate::analysis_neutral::refined_calls::go::derive_go_refinements(db).edges);
    checkpoint("go");
    tier_edges("go", &output.edges);
    output
        .edges
        .extend(crate::analysis_neutral::refined_calls::ts_js::derive_ts_js_refinements(db).edges);
    checkpoint("ts_js");
    tier_edges("ts_js", &output.edges);
    output.edges.extend(
        crate::analysis_neutral::refined_calls::summaries::derive_summary_assisted_refinements(db)
            .edges,
    );
    checkpoint("summaries");
    tier_edges("summaries", &output.edges);
    output.edges.extend(
        crate::analysis_neutral::refined_calls::extensions::derive_extension_refinements(db).edges,
    );
    checkpoint("extensions");
    tier_edges("extensions", &output.edges);
    output.edges.extend(
        derive_solver_refinements_with_inputs(db, go_semantic_functions, go_semantic_callsites)
            .edges,
    );
    // A named boundary replaces the import placeholder at the same site.
    // Keep local function candidates and open rows for mixed bindings.
    let named = output
        .edges
        .iter()
        .filter(|e| {
            e.language.is_ts_family()
                && e.synthetic_target
                    .as_deref()
                    .is_some_and(|s| s.contains('#'))
                && e.status == CallTargetStatus::Resolved
        })
        .map(|e| e.site)
        .collect::<std::collections::HashSet<_>>();
    output.edges.retain(|e| {
        e.algorithm != CallAlgorithm::ImportBinding
            || e.target_symbol.is_none()
            || e.target_function.is_some()
            || !named.contains(&e.site)
    });
    checkpoint("solver");
    tier_edges("solver", &output.edges);
    let unclaimed = unclaimed_site_edges(db, interner, &output.edges, &call_sites);
    output.edges.extend(unclaimed);
    let unproven =
        crate::analysis_neutral::refined_calls::invocation::hold_exact_edges_to_invocation(
            db,
            &mut output.edges,
        );
    tracing::debug!(
        target: "polint::kernel::stage",
        provider = REFINED_CALLS_PROVIDER_ID,
        unproven,
        "invocation check"
    );
    // Types weigh the other tiers' answer last, once it is whole: they move an
    // exact claim the checker's declarations contradict to the conservative
    // tier, list candidates at open sites, and answer sites no tier reached.
    let typed = crate::analysis_neutral::refined_calls::ts_types::typed_rows(
        db,
        ts_type_callsites,
        ts_type_callees,
        ts_type_functions,
        ts_type_file_densities,
    );
    if typed.report != TsTypeJoinReport::default() {
        tracing::info!(
            target: "polint::kernel::stage",
            provider = REFINED_CALLS_PROVIDER_ID,
            matched_callsites = typed.report.matched_callsites,
            unmatched_callsites = typed.report.unmatched_callsites,
            matched_callees = typed.report.matched_callees,
            unmatched_callees = typed.report.unmatched_callees,
            deferred_callsites = typed.report.deferred_callsites,
            "ts type tier join"
        );
    }
    let effects = crate::analysis_neutral::refined_calls::type_assignment::assign_type_tiers(
        interner,
        &mut output.edges,
        typed,
    );
    tracing::debug!(
        target: "polint::kernel::stage",
        provider = REFINED_CALLS_PROVIDER_ID,
        mismatched = effects.mismatched,
        seeded = effects.seeded,
        typed_only_sites = effects.typed_only_sites,
        "ts type tier effects"
    );
    checkpoint("ts_types");
    tier_edges("ts_types", &output.edges);
    mark_forwarded_targets(&mut output.edges);
    output = finalized_output(interner, output);
    checkpoint("normalize");

    let output_digest = if db.skip_in_memory_digests() {
        Digest::skipped_in_memory_output(manifest.id)
    } else {
        match refined_calls_output_digest(
            db,
            interner,
            manifest,
            input_snapshot,
            &calls_output_digest,
            &entrypoints_output_digest,
            &direct_summaries_output_digest,
            &type_value_alias_output_digest,
            &extensions_output_digest,
            &solver_output_digest,
            &output,
        ) {
            Ok(digest) => digest,
            Err(error) => return failed_provider_output(error.to_string()),
        }
    };
    checkpoint("digest");
    let mut cache_stats = CacheStats::default();
    cache_stats.record_recompute();

    let replaced = db.replace_refined_call_facts(output);
    checkpoint("store_metadata");
    match replaced {
        Ok(()) => RefinedCallsProviderOutput {
            diagnostics: Vec::new(),
            cache_stats,
            output_digest: Some(output_digest),
            execution: Default::default(),
        },
        Err(error) => RefinedCallsProviderOutput {
            diagnostics: vec![provider_error_diagnostic(error.to_string())],
            cache_stats,
            output_digest: None,
            execution: ProviderExecution::Failed {
                stage: ProviderFailureStage::Validation,
                reason: ProviderFailureReason::ValidationRejected,
            },
        },
    }
}

/// Import and type refinements can duplicate a forwarded target. Only
/// the frontend can tell whether a direct call to that function also
/// reaches the site. Preserve that distinction on all ordinary rows.
fn mark_forwarded_targets(edges: &mut [RefinedCallEdgeFact]) {
    let mut direct = BTreeMap::new();
    for edge in edges
        .iter()
        .filter(|e| e.may_remap_arguments() && !e.is_scheduled_callback())
    {
        if let Some(target) = edge.target_function {
            *direct.entry((edge.site, target)).or_default() |= !edge.has_remapped_arguments();
        }
    }
    if direct.is_empty() {
        return;
    }
    // Bound evidence describes argument positions. It cannot strengthen
    // the points-to claim that carried the target through a spread.
    let mut ordinary = BTreeMap::new();
    for edge in edges.iter() {
        if let Some(target) = edge.target_function
            && direct.contains_key(&(edge.site, target))
            && !edge.may_remap_arguments()
            && edge.algorithm == CallAlgorithm::PointsTo
        {
            let precision = ordinary
                .entry((edge.site, target))
                .or_insert(edge.precision);
            *precision = (*precision).min(edge.precision);
        }
    }
    for edge in edges {
        if let Some(target) = edge.target_function
            && let Some(&precision) = ordinary.get(&(edge.site, target))
            && edge.evidence.iter().any(|e| {
                matches!(
                    e.as_str(),
                    "platform:invocation:bound" | "platform:ambiguous:bound"
                )
            })
        {
            edge.precision = edge.precision.max(precision);
        }
        if let Some(target) = edge.target_function
            && let Some(&possible) = direct.get(&(edge.site, target))
            && !edge.may_remap_arguments()
        {
            edge.evidence.push(if possible {
                "platform:ambiguous:shared_target".into()
            } else {
                "platform:invocation:shared_target".into()
            });
        }
    }
}

pub fn finalized_output(
    interner: &StableKeyInterner,
    mut output: RefinedCallOutput,
) -> RefinedCallOutput {
    output = output.normalized(interner);
    for (index, edge) in output.edges.iter_mut().enumerate() {
        edge.id = crate::analysis_neutral::ids::RefinedCallEdgeId(index as u64);
    }
    output
}

/// The refined layer answers for every site it has an edge for. A site whose
/// refined edges all resolve, yet none claims the exact or the conservative
/// tier, keeps the base layer's unresolved rows as refined edges, so the
/// refined answer says it is incomplete as the base answer does.
fn unclaimed_site_edges(
    db: &impl AnalysisHost,
    interner: &StableKeyInterner,
    edges: &[RefinedCallEdgeFact],
    call_sites: &BTreeMap<CallSiteId, (Language, String)>,
) -> Vec<RefinedCallEdgeFact> {
    let mut answered = BTreeSet::new();
    let mut marked = BTreeSet::new();
    let mut reached = BTreeSet::new();
    for edge in edges {
        reached.insert(edge.site);
        if edge.status != CallTargetStatus::Resolved {
            marked.insert(edge.site);
        } else if edge.precision.tier() <= ClaimTier::Conservative {
            answered.insert(edge.site);
        }
    }
    db.unresolved_calls()
        .iter()
        .filter(|row| {
            reached.contains(&row.site)
                && !answered.contains(&row.site)
                && !marked.contains(&row.site)
        })
        .filter_map(|row| {
            let (language, site_key) = call_sites.get(&row.site)?;
            let unresolved_key = db.resolve_stable_key(row.stable_key).to_string();
            let tier = RefinedCallTier::DirectOnly;
            Some(RefinedCallEdgeFact {
                id: crate::analysis_neutral::ids::RefinedCallEdgeId(0),
                site: row.site,
                base_target: None,
                caller: row.caller,
                target_function: None,
                target_symbol: None,
                synthetic_target: None,
                language: *language,
                edge_kind: CallEdgeKind::Unknown,
                algorithm: row.algorithm,
                tier,
                status: row.status,
                reason: Some(row.reason),
                provenance: row.provenance,
                precision: row.precision,
                validation: RefinedCallValidation::Native,
                confidence: RefinedCallConfidence::Low,
                evidence: vec!["base_unresolved_call".to_string()],
                input_stable_keys: vec![unresolved_key.clone()],
                stable_key: stable_key_from_parts(
                    interner,
                    FactFamily::RefinedCallEdge,
                    &[
                        ("tier", "direct_only".to_string()),
                        ("unresolved", unresolved_key),
                        ("site", site_key.clone()),
                    ],
                ),
                assumptions: Vec::new(),
            })
        })
        .collect()
}

fn refined_edge_from_base_target(
    interner: &StableKeyInterner,
    target: &CallTargetFact,
    id: crate::analysis_neutral::ids::RefinedCallEdgeId,
    tier: RefinedCallTier,
    language: Language,
    base_target_key: String,
    site_key: &str,
) -> RefinedCallEdgeFact {
    RefinedCallEdgeFact {
        id,
        site: target.site,
        base_target: Some(target.id),
        caller: target.caller,
        target_function: target.target_function,
        target_symbol: target.target_symbol,
        synthetic_target: target.synthetic_target.clone(),
        language,
        edge_kind: target.edge_kind,
        algorithm: target.algorithm,
        tier,
        status: target.status,
        reason: target.reason,
        provenance: target.provenance,
        precision: target.precision,
        validation: validation_for_target(target),
        confidence: confidence_for_target(target),
        evidence: vec!["base_call_target".to_string()],
        input_stable_keys: vec![base_target_key.clone()],
        stable_key: stable_refined_call_key(interner, tier, &base_target_key, site_key),
        assumptions: Vec::new(),
    }
}

pub fn derive_solver_refinements(db: &impl AnalysisHost) -> RefinedCallOutput {
    derive_solver_refinements_with_inputs(db, &[], &[])
}

pub fn derive_solver_refinements_with_inputs(
    db: &impl AnalysisHost,
    go_semantic_functions: &[GoSemanticFunctionInput],
    go_semantic_callsites: &[GoSemanticCallsiteInput],
) -> RefinedCallOutput {
    let interner_handle = db.stable_key_interner();
    let interner = &interner_handle;
    let index = SolverProjectionIndex::new(db, go_semantic_functions, go_semantic_callsites);
    let mut output = RefinedCallOutput::empty();
    let mut open_sites = BTreeMap::new();
    for edge in db.solver_derived_edges() {
        let Some((refined, site)) = refined_edge_from_solver_edge(interner, &index, edge) else {
            continue;
        };
        if let EdgeClaim::Open(inflow) | EdgeClaim::ExactOpen(_, inflow) = edge.claim {
            open_sites.entry(site.id).or_insert((site, inflow));
        }
        output.edges.push(refined);
    }
    for (site, inflow) in open_sites.into_values() {
        output.edges.push(open_site_row(interner, site, inflow));
    }
    let modeled = db
        .semantic_constraints()
        .iter()
        .filter_map(|constraint| match constraint.kind {
            ConstraintKind::ModelEdge { source, .. } => Some(source),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    for source in modeled {
        let Some(site) = index.callsite_by_node.get(&source).copied() else {
            continue;
        };
        let site_key = interner.resolve(site.stable_key).to_string();
        output.edges.push(RefinedCallEdgeFact {
            id: crate::analysis_neutral::ids::RefinedCallEdgeId(0),
            site: site.id,
            base_target: None,
            caller: site.caller,
            target_function: None,
            target_symbol: None,
            synthetic_target: None,
            language: site.language,
            edge_kind: CallEdgeKind::Unknown,
            algorithm: solver_algorithm_for_site(site),
            tier: RefinedCallTier::PointsToAssisted,
            status: CallTargetStatus::Unresolved,
            reason: Some(UnresolvedCallReason::Unknown),
            provenance: CallProvenance::Model,
            precision: CallPrecision::Unknown,
            validation: RefinedCallValidation::ReferentiallyValidated,
            confidence: RefinedCallConfidence::Low,
            evidence: vec!["platform_model_open".into()],
            input_stable_keys: vec![site_key.clone()],
            stable_key: stable_key_from_parts(
                interner,
                FactFamily::RefinedCallEdge,
                &[("platform_open", site_key)],
            ),
            assumptions: Vec::new(),
        });
    }
    output
}

/// The row that says an open site may reach callees its edges do not list,
/// and how values from outside reach its callee set.
fn open_site_row(
    interner: &StableKeyInterner,
    site: &CallSiteFact,
    inflow: Inflow,
) -> RefinedCallEdgeFact {
    let site_key = interner.resolve(site.stable_key).to_string();
    RefinedCallEdgeFact {
        id: crate::analysis_neutral::ids::RefinedCallEdgeId(0),
        site: site.id,
        base_target: None,
        caller: site.caller,
        target_function: None,
        target_symbol: None,
        synthetic_target: None,
        language: site.language,
        edge_kind: CallEdgeKind::Unknown,
        algorithm: solver_algorithm_for_site(site),
        tier: RefinedCallTier::PointsToAssisted,
        status: CallTargetStatus::Unresolved,
        reason: Some(UnresolvedCallReason::Inflow(inflow)),
        provenance: CallProvenance::Model,
        precision: CallPrecision::Unknown,
        assumptions: Vec::new(),
        validation: RefinedCallValidation::ReferentiallyValidated,
        confidence: RefinedCallConfidence::Low,
        evidence: vec!["solver_open".into(), format!("inflow:{}", inflow.label())],
        input_stable_keys: vec![site_key.clone()],
        stable_key: stable_key_from_parts(
            interner,
            FactFamily::RefinedCallEdge,
            &[("solver_open", site_key)],
        ),
    }
}

fn refined_edge_from_solver_edge<'a>(
    interner: &StableKeyInterner,
    index: &SolverProjectionIndex<'a>,
    edge: &DerivedEdgeFact,
) -> Option<(RefinedCallEdgeFact, &'a CallSiteFact)> {
    let modeled = edge.provenance.constraint_kind == "model_edge";
    if edge.provenance.constraint_kind != "call_constraint" && !modeled {
        return None;
    }
    let model_site = index.callsite_by_node.get(&edge.source).copied();
    let caller = if modeled {
        model_site?.caller
    } else {
        index.function_by_node.get(&edge.source).copied()?
    };
    let model = modeled
        .then(|| {
            edge.provenance
                .contributing_facts
                .iter()
                .find_map(|fact| index.platform.get(&fact.stable_key).copied())
        })
        .flatten();
    let boundary = model.map(|m| {
        m.strip_prefix("callback:")
            .or_else(|| m.strip_prefix("invocation:"))
            .or_else(|| m.strip_prefix("ambiguous:"))
            .unwrap_or(m)
    });
    let import = boundary.and_then(|m| m.strip_prefix("import:"));
    let external = import.or_else(|| boundary.and_then(|m| m.strip_prefix("external:")));
    let target_function = index.function_by_node.get(&edge.target).copied();
    if target_function.is_none() && external.is_none() {
        return None;
    }
    let site = if modeled {
        model_site?
    } else {
        index.callsite_for_solver_edge(edge)?
    };
    if site.caller != caller {
        return None;
    }
    let (precision, assumptions) = if modeled {
        (CallPrecision::Conservative, Vec::new())
    } else {
        claimed_precision(edge)
    };

    let refined = RefinedCallEdgeFact {
        id: crate::analysis_neutral::ids::RefinedCallEdgeId(0),
        site: site.id,
        base_target: None,
        caller,
        target_function,
        target_symbol: None,
        synthetic_target: external.map(str::to_owned),
        language: site.language,
        edge_kind: solver_edge_kind_for_site(site),
        algorithm: if import.is_some() {
            CallAlgorithm::ImportBinding
        } else if external.is_some() || model.is_some_and(|m| m.starts_with("callback:")) {
            CallAlgorithm::FrameworkModel
        } else {
            solver_algorithm_for_site(site)
        },
        tier: RefinedCallTier::PointsToAssisted,
        status: call_status_for_solver_edge(edge.status),
        reason: unresolved_reason_for_solver_edge(edge.status),
        provenance: if import.is_some() {
            CallProvenance::ImportBinding
        } else {
            CallProvenance::Model
        },
        precision,
        assumptions,
        validation: RefinedCallValidation::ReferentiallyValidated,
        confidence: confidence_for_solver_edge(edge.status),
        evidence: {
            let mut evidence = solver_evidence(edge);
            if let Some(model) = model {
                evidence.push(format!("platform:{model}"));
            }
            evidence
        },
        input_stable_keys: solver_input_stable_keys(interner, edge),
        stable_key: stable_refined_call_key_from_solver_edge(
            interner,
            site,
            edge,
            target_function
                .and_then(|id| index.function_key_by_id.get(&id).copied())
                .map(|key| format!("fn:{}", interner.resolve(key)))
                .or_else(|| external.map(|label| format!("ext:{label}")))
                .as_deref(),
            model.is_some_and(|m| m.starts_with("callback:")),
        ),
    };
    Some((refined, site))
}

struct SolverProjectionIndex<'a> {
    platform: HashMap<StableKeyId, &'a str>,
    callsite_by_node: HashMap<crate::analysis_neutral::ids::SemanticNodeId, &'a CallSiteFact>,
    function_by_node: HashMap<crate::analysis_neutral::ids::SemanticNodeId, FunctionId>,
    function_key_by_id: HashMap<FunctionId, StableKeyId>,
    // The host and the solver share one interner for this run. Only use
    // these handles for lookup, never for output ordering or persistence.
    callsite_by_stable_key: HashMap<StableKeyId, &'a CallSiteFact>,
    /// The call site of each callsite node, by the node's stable key. A
    /// derived edge names the node of the site it was derived at, and also
    /// the calls whose bindings carried the target there, which are other
    /// sites: the node decides.
    callsite_by_node_key: HashMap<StableKeyId, &'a CallSiteFact>,
}

impl<'a> SolverProjectionIndex<'a> {
    fn new(
        db: &'a impl AnalysisHost,
        go_semantic_functions: &'a [GoSemanticFunctionInput],
        go_semantic_callsites: &'a [GoSemanticCallsiteInput],
    ) -> Self {
        let function_by_node = db
            .semantic_nodes()
            .iter()
            .filter_map(|node| {
                let NodeKind::Function(function) = node.kind else {
                    return None;
                };
                Some((node.id, function))
            })
            .collect();
        let function_key_by_id = db
            .semantic_nodes()
            .iter()
            .filter_map(|node| {
                let NodeKind::Function(function) = node.kind else {
                    return None;
                };
                Some((function, node.stable_key))
            })
            .collect();
        let callsite_by_id = db
            .call_sites()
            .iter()
            .map(|site| (site.id, site))
            .collect::<HashMap<_, _>>();
        let callsite_id_by_node = db
            .semantic_nodes()
            .iter()
            .filter_map(|node| {
                let NodeKind::Callsite(callsite) = node.kind else {
                    return None;
                };
                Some((node.id, callsite))
            })
            .collect::<HashMap<_, _>>();
        let callsite_by_node_key = db
            .semantic_nodes()
            .iter()
            .filter_map(|node| {
                let NodeKind::Callsite(callsite) = node.kind else {
                    return None;
                };
                let site = callsite_by_id.get(&callsite).copied()?;
                Some((node.stable_key, site))
            })
            .collect();
        let mut callsite_by_stable_key = db
            .call_sites()
            .iter()
            .map(|site| (site.stable_key, site))
            .collect::<HashMap<_, _>>();
        let mut platform = HashMap::new();
        for constraint in db.semantic_constraints() {
            if let ConstraintKind::ModelEdge { evidence, .. } = &constraint.kind
                && crate::analysis_neutral::adaptation::platform::is_platform_model_edge(evidence)
                && let Some(name) = evidence[0]
                    .strip_prefix(crate::analysis_neutral::adaptation::platform::EVIDENCE_PREFIX)
                && (name.starts_with("import:")
                    || name.starts_with("external:")
                    || name.starts_with("callback:")
                    || name.starts_with("invocation:")
                    || name.starts_with("ambiguous:"))
            {
                platform.insert(constraint.stable_key, name);
            }
            let ConstraintKind::CallConstraint { callsite, .. } = &constraint.kind else {
                continue;
            };
            let Some(site) = callsite_id_by_node
                .get(callsite)
                .and_then(|callsite| callsite_by_id.get(callsite))
                .copied()
            else {
                continue;
            };
            callsite_by_stable_key.insert(constraint.stable_key, site);
        }
        let join = GoSemanticJoinIndex::build(db, go_semantic_functions);
        for callsite in go_semantic_callsites {
            let Some(site) = core_callsite_for_go_semantic_callsite(db, &join, callsite) else {
                continue;
            };
            callsite_by_stable_key.insert(callsite.stable_key, site);
        }
        let callsite_by_node = callsite_id_by_node
            .iter()
            .filter_map(|(node, id)| Some((*node, *callsite_by_id.get(id)?)))
            .collect();
        Self {
            platform,
            callsite_by_node,
            function_by_node,
            function_key_by_id,
            callsite_by_stable_key,
            callsite_by_node_key,
        }
    }

    fn callsite_for_solver_edge(&self, edge: &DerivedEdgeFact) -> Option<&'a CallSiteFact> {
        let site_by = |index: &HashMap<StableKeyId, &'a CallSiteFact>| {
            edge.provenance
                .contributing_facts
                .iter()
                .find_map(|fact| index.get(&fact.stable_key).copied())
        };
        site_by(&self.callsite_by_node_key).or_else(|| site_by(&self.callsite_by_stable_key))
    }
}

/// The three whole-program joins the Go semantic projection performs, keyed.
///
/// `core_callsite_for_go_semantic_callsite` ran once per sidecar call-site row
/// (286,671 to 362,952 rows on the benchmarked backend) and scanned every native
/// call site, then, through the caller match, every Go semantic function and
/// every native function per row (research doc section 3.2, the refined-calls
/// row: O(rows x sites)). Each bucket below is in the source collection's own
/// order and each caller keeps the predicate and the tie-break it always had.
struct GoSemanticJoinIndex<'a> {
    call_sites_by_file_span: HashMap<(FileId, Language, FileId, u32, u32), Vec<&'a CallSiteFact>>,
    functions_by_file_name: HashMap<(FileId, Language), HashMap<&'a str, Vec<&'a FunctionFact>>>,
    go_functions_by_qualified: HashMap<&'a str, Vec<&'a GoSemanticFunctionInput>>,
}

impl<'a> GoSemanticJoinIndex<'a> {
    fn build(
        db: &'a impl AnalysisHost,
        go_semantic_functions: &'a [GoSemanticFunctionInput],
    ) -> Self {
        // `same_byte_span` compares the span's own file as well as the byte
        // range, and the legacy filter tested `site.file` and the language beside
        // it, so all five fields are in the key.
        let mut call_sites_by_file_span: HashMap<_, Vec<&'a CallSiteFact>> = HashMap::new();
        for site in db.call_sites() {
            call_sites_by_file_span
                .entry((
                    site.file,
                    site.language,
                    site.span.file,
                    site.span.start_byte,
                    site.span.end_byte,
                ))
                .or_default()
                .push(site);
        }

        let mut functions_by_file_name: HashMap<_, HashMap<&'a str, Vec<&'a FunctionFact>>> =
            HashMap::new();
        for core in db.functions() {
            functions_by_file_name
                .entry((core.file, core.language))
                .or_default()
                .entry(core.name.as_str())
                .or_default()
                .push(core);
        }

        let mut go_functions_by_qualified: HashMap<_, Vec<&'a GoSemanticFunctionInput>> =
            HashMap::new();
        for function in go_semantic_functions {
            go_functions_by_qualified
                .entry(function.qualified.as_str())
                .or_default()
                .push(function);
        }

        Self {
            call_sites_by_file_span,
            functions_by_file_name,
            go_functions_by_qualified,
        }
    }

    fn call_sites_at(&self, file: FileId, span: &Span) -> &[&'a CallSiteFact] {
        self.call_sites_by_file_span
            .get(&(
                file,
                Language::Go,
                span.file,
                span.start_byte,
                span.end_byte,
            ))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn core_functions_named<'index>(
        &'index self,
        file: FileId,
        name: &str,
    ) -> &'index [&'a FunctionFact] {
        self.functions_by_file_name
            .get(&(file, Language::Go))
            .and_then(|by_name| by_name.get(name))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn go_functions_qualified(&self, qualified: &str) -> &[&'a GoSemanticFunctionInput] {
        self.go_functions_by_qualified
            .get(qualified)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

fn core_callsite_for_go_semantic_callsite<'a>(
    db: &'a impl AnalysisHost,
    join: &GoSemanticJoinIndex<'a>,
    callsite: &GoSemanticCallsiteInput,
) -> Option<&'a CallSiteFact> {
    let file = callsite.file?;
    let span = callsite.span.as_ref()?;
    let mut candidates = join.call_sites_at(file, span).to_vec();
    let caller = core_function_for_go_semantic_function(join, &callsite.caller);
    if let Some(caller) = caller {
        let caller_matches = candidates
            .iter()
            .copied()
            .filter(|site| site.caller == caller)
            .collect::<Vec<_>>();
        if !caller_matches.is_empty() {
            candidates = caller_matches;
        }
    }
    let dynamic_matches = candidates
        .iter()
        .copied()
        .filter(|site| {
            matches!(
                site.status,
                CallTargetStatus::Unresolved | CallTargetStatus::Ambiguous
            )
        })
        .collect::<Vec<_>>();
    if !dynamic_matches.is_empty() {
        candidates = dynamic_matches;
    }
    candidates
        .into_iter()
        .min_by_key(|site| db.resolve_stable_key(site.stable_key))
}

fn core_function_for_go_semantic_function(
    join: &GoSemanticJoinIndex<'_>,
    qualified: &str,
) -> Option<FunctionId> {
    join.go_functions_qualified(qualified)
        .iter()
        .copied()
        .filter_map(|function| core_function_for_go_semantic_fact(join, function))
        .next()
}

fn core_function_for_go_semantic_fact(
    join: &GoSemanticJoinIndex<'_>,
    function: &GoSemanticFunctionInput,
) -> Option<FunctionId> {
    let file = function.file?;
    let span = function.span.as_ref()?;
    matching_core_function_for_go_semantic_span(join, file, &function.name, span)
        .map(|core| core.id)
}

fn matching_core_function_for_go_semantic_span<'a>(
    join: &GoSemanticJoinIndex<'a>,
    file: FileId,
    name: &str,
    span: &Span,
) -> Option<&'a FunctionFact> {
    let bucket = join.core_functions_named(file, name);
    if let Some(exact) = bucket
        .iter()
        .copied()
        .find(|core| same_byte_span(&core.span, span))
    {
        return Some(exact);
    }
    if span.start_byte != span.end_byte {
        return None;
    }
    bucket
        .iter()
        .copied()
        .filter(|core| {
            core.span.start_byte <= span.start_byte && span.start_byte <= core.span.end_byte
        })
        .min_by_key(|core| core.span.end_byte.saturating_sub(core.span.start_byte))
}

fn same_byte_span(left: &Span, right: &Span) -> bool {
    left.file == right.file
        && left.start_byte == right.start_byte
        && left.end_byte == right.end_byte
}

fn solver_edge_kind_for_site(site: &CallSiteFact) -> CallEdgeKind {
    match site.kind {
        CallSyntaxKind::Method | CallSyntaxKind::Member => CallEdgeKind::Method,
        CallSyntaxKind::Constructor | CallSyntaxKind::New => CallEdgeKind::Constructor,
        CallSyntaxKind::GoRoutine => CallEdgeKind::Spawn,
        CallSyntaxKind::Deferred => CallEdgeKind::Deferred,
        CallSyntaxKind::FunctionValue => CallEdgeKind::FunctionValue,
        CallSyntaxKind::Function => CallEdgeKind::FunctionValue,
        _ => CallEdgeKind::Unknown,
    }
}

fn solver_algorithm_for_site(site: &CallSiteFact) -> CallAlgorithm {
    match site.language {
        Language::Go => CallAlgorithm::GoRta,
        language if language.is_ts_family() => CallAlgorithm::PointsTo,
        _ => CallAlgorithm::PointsTo,
    }
}

fn call_status_for_solver_edge(status: PointsToStatus) -> CallTargetStatus {
    match status {
        PointsToStatus::Present => CallTargetStatus::Resolved,
        PointsToStatus::Unknown => CallTargetStatus::Unresolved,
        PointsToStatus::Unsupported => CallTargetStatus::Unsupported,
        PointsToStatus::SetupMissing => CallTargetStatus::SetupMissing,
        PointsToStatus::BudgetExceeded | PointsToStatus::IndirectionBound => {
            CallTargetStatus::BudgetExceeded
        }
    }
}

fn unresolved_reason_for_solver_edge(status: PointsToStatus) -> Option<UnresolvedCallReason> {
    match status {
        PointsToStatus::BudgetExceeded => Some(UnresolvedCallReason::BudgetExceeded),
        PointsToStatus::IndirectionBound => Some(UnresolvedCallReason::IndirectionBound),
        PointsToStatus::SetupMissing => Some(UnresolvedCallReason::SetupMissing),
        PointsToStatus::Unsupported => Some(UnresolvedCallReason::UnsupportedSyntax),
        PointsToStatus::Unknown => Some(UnresolvedCallReason::Unknown),
        PointsToStatus::Present => None,
    }
}

/// The precision a solver edge states, and the assumptions an exact one
/// rests on. Only an exact claim makes an edge exact; a set the solve did not
/// claim a tier for may still miss values, so it is conservative. An exact
/// claim at an open site is exact too: its site keeps the open row.
fn claimed_precision(edge: &DerivedEdgeFact) -> (CallPrecision, Vec<Assumption>) {
    match &edge.claim {
        EdgeClaim::Exact(assumptions) | EdgeClaim::ExactOpen(assumptions, _)
            if !assumptions.is_empty() =>
        {
            (CallPrecision::Exact, assumptions.clone())
        }
        EdgeClaim::Exact(_)
        | EdgeClaim::ExactOpen(..)
        | EdgeClaim::Complete
        | EdgeClaim::Open(_) => (CallPrecision::Conservative, Vec::new()),
        EdgeClaim::Unassigned => (call_precision_for_solver_edge(edge.precision), Vec::new()),
    }
}

fn call_precision_for_solver_edge(precision: PointsToPrecision) -> CallPrecision {
    match precision {
        PointsToPrecision::FlowInsensitive | PointsToPrecision::LocalFlowSensitive => {
            CallPrecision::Conservative
        }
        PointsToPrecision::SummaryProjected | PointsToPrecision::Heuristic => {
            CallPrecision::Heuristic
        }
        PointsToPrecision::Unknown => CallPrecision::Unknown,
        PointsToPrecision::Unsupported => CallPrecision::Unsupported,
    }
}

fn confidence_for_solver_edge(status: PointsToStatus) -> RefinedCallConfidence {
    match status {
        PointsToStatus::Present => RefinedCallConfidence::Medium,
        PointsToStatus::BudgetExceeded | PointsToStatus::IndirectionBound => {
            RefinedCallConfidence::Low
        }
        PointsToStatus::Unknown | PointsToStatus::Unsupported | PointsToStatus::SetupMissing => {
            RefinedCallConfidence::Low
        }
    }
}

fn solver_evidence(edge: &DerivedEdgeFact) -> Vec<String> {
    vec![
        "solver_derived_edge".to_string(),
        format!("constraint:{}", edge.provenance.constraint_kind),
    ]
}

fn solver_input_stable_keys(interner: &StableKeyInterner, edge: &DerivedEdgeFact) -> Vec<String> {
    let mut keys = vec![interner.resolve(edge.stable_key).to_string()];
    keys.extend(
        edge.provenance
            .contributing_facts
            .iter()
            .map(|fact| interner.resolve(fact.stable_key).to_string()),
    );
    keys
}

fn stable_refined_call_key_from_solver_edge(
    interner: &StableKeyInterner,
    site: &CallSiteFact,
    edge: &DerivedEdgeFact,
    target_key: Option<&str>,
    scheduled: bool,
) -> StableKeyId {
    let site_target = format!(
        "{}:{}",
        if scheduled { "scheduled" } else { "direct" },
        target_key.unwrap_or("")
    );
    stable_key_from_parts(
        interner,
        FactFamily::RefinedCallEdge,
        &[
            ("tier", format!("{:?}", RefinedCallTier::PointsToAssisted)),
            ("site_target", site_target),
            ("solver_edge", interner.resolve(edge.stable_key).to_string()),
            ("site", interner.resolve(site.stable_key).to_string()),
        ],
    )
}

fn validation_for_target(target: &CallTargetFact) -> RefinedCallValidation {
    match target.status {
        CallTargetStatus::Rejected => RefinedCallValidation::Rejected,
        _ => RefinedCallValidation::Native,
    }
}

/// The most any refined edge built on `target` may claim. A candidate the Go
/// frontend's variable-type, class-hierarchy or rapid-type analysis found for a
/// call through an interface or a function value may be called there; only a
/// callee the call names must be.
pub(crate) fn target_confidence_ceiling(target: &CallTargetFact) -> RefinedCallConfidence {
    if matches!(
        target.algorithm,
        CallAlgorithm::GoVta | CallAlgorithm::GoCha | CallAlgorithm::GoRta
    ) {
        RefinedCallConfidence::Medium
    } else {
        RefinedCallConfidence::High
    }
}

fn confidence_for_target(target: &CallTargetFact) -> RefinedCallConfidence {
    match target.status {
        CallTargetStatus::Resolved => target_confidence_ceiling(target),
        CallTargetStatus::Ambiguous => RefinedCallConfidence::Medium,
        CallTargetStatus::Unresolved
        | CallTargetStatus::Unsupported
        | CallTargetStatus::SetupMissing
        | CallTargetStatus::BudgetExceeded
        | CallTargetStatus::Rejected
        | CallTargetStatus::Unreachable => RefinedCallConfidence::Low,
    }
}

pub fn stable_refined_call_key(
    interner: &StableKeyInterner,
    tier: RefinedCallTier,
    base_target_key: &str,
    site_key: &str,
) -> StableKeyId {
    stable_key_from_parts(
        interner,
        FactFamily::RefinedCallEdge,
        &[
            ("tier", format!("{tier:?}")),
            ("base_target", base_target_key.to_string()),
            ("site", site_key.to_string()),
        ],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn refined_calls_output_digest(
    db: &(impl AnalysisHost + Sync),
    interner: &StableKeyInterner,
    manifest: &ProviderManifest,
    input_snapshot: &InputSnapshot,
    calls_output_digest: &Digest,
    entrypoints_output_digest: &Digest,
    direct_summaries_output_digest: &Digest,
    type_value_alias_output_digest: &Digest,
    extensions_output_digest: &Digest,
    solver_output_digest: &Digest,
    output: &RefinedCallOutput,
) -> Result<Digest, crate::analysis_neutral::error::AnalysisError> {
    let upstream = vec![
        calls_output_digest.clone(),
        entrypoints_output_digest.clone(),
        direct_summaries_output_digest.clone(),
        type_value_alias_output_digest.clone(),
        extensions_output_digest.clone(),
        solver_output_digest.clone(),
    ];
    let mut parts = vec![
        format!("provider_id={}", manifest.id),
        format!("provider_version={}", manifest.provider_version()),
        format!("schema={}", manifest.primary_schema_label()),
        format!("parameters={}", refined_calls_provider_parameter_digest()),
        format!(
            "input_parameters={}",
            refined_calls_provider_parameter_digest_for_snapshot(input_snapshot, &upstream)
        ),
        format!("config={}", input_snapshot.config.digest),
        format!("calls={calls_output_digest}"),
        format!("entrypoints={entrypoints_output_digest}"),
        format!("direct_summaries={direct_summaries_output_digest}"),
        format!("type_value_alias={type_value_alias_output_digest}"),
        format!("extensions={extensions_output_digest}"),
        format!("solver={solver_output_digest}"),
    ];
    extend_component_parts(
        &mut parts,
        "go_lifecycle",
        &input_snapshot.go_lifecycle.components,
    );
    extend_component_parts(
        &mut parts,
        "ts_js_lifecycle",
        &input_snapshot.ts_js_lifecycle.components,
    );
    extend_component_parts(&mut parts, "model", &input_snapshot.models);
    extend_component_parts(&mut parts, "extension", &input_snapshot.extensions);
    extend_component_parts(&mut parts, "tool", &input_snapshot.tool_invocations);
    let relations = RelationIndex::build(db);
    if output.edges.is_empty() {
        parts.push("refined_calls_output=empty".to_string());
    }
    // Every relation is checked before any edge is hashed, so a dangling one
    // still fails the digest and the hashing itself cannot.
    for edge in &output.edges {
        check_edge_relations(&relations, edge)?;
    }
    // Edges are hashed in storage order, in parallel: `finalized_output` sorts
    // them by stable-key text and numbers them, so the order is a function of
    // the edges.
    let edges = Digest::of_rows(
        DigestKind::ProviderOutput,
        "refined_call_edge",
        &output.edges,
        || (),
        |digest, (), edge| match refined_call_edge_payload(db, interner, &relations, edge) {
            Ok(payload) => digest.part(&payload),
            Err(error) => digest.part(&error.to_string()),
        },
    );

    parts.sort();
    let refs = parts.iter().map(String::as_str).collect::<Vec<_>>();
    let mut digest = Digest::builder(DigestKind::ProviderOutput, "refined_calls_output");
    for part in refs {
        digest.part(part);
    }
    digest.part(&edges.value);
    Ok(digest.finish())
}

/// Fails on the first relation of `edge` that names no fact.
fn check_edge_relations(
    relations: &RelationIndex<'_>,
    edge: &RefinedCallEdgeFact,
) -> Result<(), crate::analysis_neutral::error::AnalysisError> {
    let related = [
        Some((FactFamily::CallSite, edge.site.0)),
        edge.base_target
            .map(|target| (FactFamily::CallTarget, target.0)),
        Some((FactFamily::Function, edge.caller.0)),
        edge.target_function
            .map(|function| (FactFamily::Function, function.0)),
        edge.target_symbol
            .map(|symbol| (FactFamily::Symbol, symbol.0)),
    ];
    for (family, run_id) in related.into_iter().flatten() {
        if !relations.contains(family, run_id) {
            return Err(crate::analysis_neutral::error::AnalysisError::InvalidFact {
                provider: REFINED_CALLS_PROVIDER_ID,
                reason: format!("dangling {} relation with run id {run_id}", family.label()),
            });
        }
    }
    Ok(())
}

fn extend_component_parts(parts: &mut Vec<String>, prefix: &str, components: &[InputComponent]) {
    if components.is_empty() {
        parts.push(format!("{prefix}=absent"));
        return;
    }
    parts.extend(components.iter().map(|component| {
        format!(
            "{prefix}:{}:{:?}:{}",
            component.name, component.status, component.digest
        )
    }));
}

fn refined_call_edge_payload(
    db: &impl AnalysisHost,
    interner: &StableKeyInterner,
    relations: &RelationIndex<'_>,
    edge: &RefinedCallEdgeFact,
) -> Result<String, crate::analysis_neutral::error::AnalysisError> {
    let stable_key = interner.resolve(edge.stable_key);
    let payload = RefinedCallEdgeDigest {
        site_key: relation_stable_key(db, interner, relations, FactFamily::CallSite, edge.site.0)?,
        base_target_key: edge
            .base_target
            .map(|target| {
                relation_stable_key(db, interner, relations, FactFamily::CallTarget, target.0)
            })
            .transpose()?,
        caller_key: relation_stable_key(
            db,
            interner,
            relations,
            FactFamily::Function,
            edge.caller.0,
        )?,
        target_function_key: edge
            .target_function
            .map(|function| {
                relation_stable_key(db, interner, relations, FactFamily::Function, function.0)
            })
            .transpose()?,
        target_symbol_key: edge
            .target_symbol
            .map(|symbol| {
                relation_stable_key(db, interner, relations, FactFamily::Symbol, symbol.0)
            })
            .transpose()?,
        synthetic_target: edge.synthetic_target.as_deref(),
        language: edge.language,
        edge_kind: edge.edge_kind,
        algorithm: edge.algorithm,
        tier: edge.tier,
        status: edge.status,
        reason: edge.reason,
        provenance: edge.provenance,
        precision: edge.precision,
        validation: edge.validation,
        confidence: edge.confidence,
        evidence: &edge.evidence,
        input_stable_keys: &edge.input_stable_keys,
        stable_key: stable_key.as_ref(),
    };
    serde_json::to_string(&payload).map_err(|error| {
        crate::analysis_neutral::error::AnalysisError::InvalidFact {
            provider: REFINED_CALLS_PROVIDER_ID,
            reason: format!("failed to serialize refined call digest payload: {error}"),
        }
    })
}

/// The rows an edge's digest payload names, by run id: the first row with each
/// id, as a scan for it would find.
struct RelationIndex<'db> {
    call_sites: HashMap<u64, &'db crate::analysis_neutral::calls::facts::CallSiteFact>,
    call_targets: HashMap<u64, &'db CallTargetFact>,
    functions: HashMap<u64, &'db crate::analysis_api::FunctionFact>,
    symbols: HashMap<u64, &'db crate::analysis_api::SymbolFact>,
}

impl<'db> RelationIndex<'db> {
    fn build(db: &'db impl AnalysisHost) -> Self {
        let mut call_sites = HashMap::new();
        for site in db.call_sites() {
            call_sites.entry(site.id.0).or_insert(site);
        }
        let mut call_targets = HashMap::new();
        for target in db.call_targets() {
            call_targets.entry(target.id.0).or_insert(target);
        }
        let mut functions = HashMap::new();
        for function in db.functions() {
            functions.entry(function.id.0).or_insert(function);
        }
        let mut symbols = HashMap::new();
        for symbol in db.symbols() {
            symbols.entry(symbol.id.0).or_insert(symbol);
        }
        Self {
            call_sites,
            call_targets,
            functions,
            symbols,
        }
    }

    fn contains(&self, family: FactFamily, run_id: u64) -> bool {
        match family {
            FactFamily::CallSite => self.call_sites.contains_key(&run_id),
            FactFamily::CallTarget => self.call_targets.contains_key(&run_id),
            FactFamily::Function => self.functions.contains_key(&run_id),
            FactFamily::Symbol => self.symbols.contains_key(&run_id),
            _ => false,
        }
    }
}

fn relation_stable_key(
    db: &impl AnalysisHost,
    interner: &StableKeyInterner,
    relations: &RelationIndex<'_>,
    family: FactFamily,
    run_id: u64,
) -> Result<String, crate::analysis_neutral::error::AnalysisError> {
    if !relations.contains(family, run_id) {
        return Err(crate::analysis_neutral::error::AnalysisError::InvalidFact {
            provider: REFINED_CALLS_PROVIDER_ID,
            reason: format!("dangling {} relation with run id {run_id}", family.label()),
        });
    }
    if let Some(metadata) = db.metadata_for(FactRef::new(family, run_id)) {
        return Ok(db.resolve_stable_key(metadata.stable_key).to_string());
    }

    let stable_key = match family {
        FactFamily::CallSite => relations
            .call_sites
            .get(&run_id)
            .map(|site| interner.resolve(site.stable_key).to_string()),
        FactFamily::CallTarget => relations
            .call_targets
            .get(&run_id)
            .map(|target| interner.resolve(target.stable_key).to_string()),
        FactFamily::Function => relations.functions.get(&run_id).map(|function| {
            stable_key_text_from_parts(
                FactFamily::Function,
                &[
                    ("path", db.path_for(function.file)),
                    ("language", format!("{:?}", function.language)),
                    ("name", function.name.clone()),
                    ("span", stable_span(&function.span)),
                ],
            )
        }),
        FactFamily::Symbol => relations
            .symbols
            .get(&run_id)
            .map(|symbol| interner.resolve(symbol.stable_key).to_string()),
        _ => None,
    };
    stable_key.ok_or_else(
        || crate::analysis_neutral::error::AnalysisError::InvalidFact {
            provider: REFINED_CALLS_PROVIDER_ID,
            reason: format!("dangling {} relation with run id {run_id}", family.label()),
        },
    )
}

fn stable_span(span: &Span) -> String {
    format!(
        "{}-{}:{}:{}-{}:{}",
        span.start_byte,
        span.end_byte,
        span.start_line,
        span.start_col,
        span.end_line,
        span.end_col
    )
}

#[derive(Serialize)]
struct RefinedCallEdgeDigest<'a> {
    site_key: String,
    base_target_key: Option<String>,
    caller_key: String,
    target_function_key: Option<String>,
    target_symbol_key: Option<String>,
    synthetic_target: Option<&'a str>,
    language: Language,
    edge_kind: CallEdgeKind,
    algorithm: CallAlgorithm,
    tier: RefinedCallTier,
    status: CallTargetStatus,
    reason: Option<UnresolvedCallReason>,
    provenance: CallProvenance,
    precision: CallPrecision,
    validation: RefinedCallValidation,
    confidence: RefinedCallConfidence,
    evidence: &'a [String],
    input_stable_keys: &'a [String],
    stable_key: &'a str,
}

fn failed_provider_output(message: String) -> RefinedCallsProviderOutput {
    let mut cache_stats = CacheStats::default();
    cache_stats.record_recompute();
    RefinedCallsProviderOutput {
        diagnostics: vec![provider_error_diagnostic(message)],
        cache_stats,
        output_digest: None,
        execution: ProviderExecution::Failed {
            stage: ProviderFailureStage::Validation,
            reason: ProviderFailureReason::ValidationRejected,
        },
    }
}

fn provider_error_diagnostic(message: String) -> Diagnostic {
    Diagnostic::error(
        "polint/internal",
        "<workspace>",
        DiagnosticRange::point(1, 1),
        format!("Refined calls provider failed: {message}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_api::{
        CachePolicy, FunctionFact, GoLifecycleSnapshot, InputComponentStatus, PrecisionCeiling,
        ProviderKind, SchemaVersion, SymbolFact, SymbolKind, SymbolNamespace, SymbolPrecision,
        TsJsLifecycleSnapshot,
    };
    use crate::analysis_neutral::LocalAnalysisDb;
    use crate::analysis_neutral::calls::facts::{CallCallee, CallSiteFact};
    use crate::analysis_neutral::calls::store::CallOutput;
    use crate::analysis_neutral::ids::{CallSiteId, CallTargetId, MirBodyId, MirOpId};
    use std::path::PathBuf;

    /// W1 commit 4: the Go semantic projection's three whole-program joins became
    /// `GoSemanticJoinIndex`. Two native call sites share a span and differ only
    /// in their caller, which is the narrowing step the index must not lose, and
    /// the `min_by_key` on the resolved stable key is the tie-break behind it.
    #[test]
    fn the_go_semantic_callsite_join_keeps_the_caller_match_and_the_key_tie_break() {
        use crate::analysis_neutral::calls::facts::{
            CallPrecision, CallSyntaxKind, CallTargetStatus,
        };

        let mut db = LocalAnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("main.go"),
            "main.go".to_string(),
            "package main\n".to_string(),
        );
        let alpha_span = Span::new(file, 10, 40, 2, 1, 4, 2);
        let beta_span = Span::new(file, 50, 90, 6, 1, 8, 2);
        let alpha = db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            "alpha".to_string(),
            alpha_span,
            Language::Go,
            false,
            true,
            1,
            Vec::new(),
        ));
        let beta = db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            "beta".to_string(),
            beta_span.clone(),
            Language::Go,
            false,
            true,
            1,
            Vec::new(),
        ));

        // Both call sites sit at the same span; only the caller tells them apart.
        let call_span = Span::new(file, 20, 30, 3, 3, 3, 13);
        let interner = db.stable_key_interner();
        let site = |id: u64, caller: FunctionId, key: &str| CallSiteFact {
            in_throw: false,
            id: CallSiteId(id),
            language: Language::Go,
            file,
            caller,
            owner_symbol: None,
            body: MirBodyId(id),
            operation: MirOpId(id),
            span: call_span.clone(),
            kind: CallSyntaxKind::Function,
            callee: CallCallee::Identifier {
                reference: None,
                name: "callee".to_string(),
            },
            receiver: None,
            arguments: Vec::new(),
            result: None,
            status: CallTargetStatus::Resolved,
            precision: CallPrecision::Exact,
            stable_key: interner.intern(key.to_string()),
        };
        db.replace_call_facts(CallOutput {
            sites: vec![
                site(1, alpha, "call-site:zz-in-alpha"),
                site(2, beta, "call-site:aa-in-beta"),
            ],
            targets: Vec::new(),
            unresolved: Vec::new(),
        })
        .expect("call facts should store");

        let go_functions = vec![GoSemanticFunctionInput {
            qualified: "main.beta".to_string(),
            name: "beta".to_string(),
            file: Some(file),
            span: Some(beta_span),
        }];
        let join = GoSemanticJoinIndex::build(&db, &go_functions);

        // The caller narrows two same-span candidates to one, even though the
        // other one's resolved key sorts first.
        let matched = core_callsite_for_go_semantic_callsite(
            &db,
            &join,
            &GoSemanticCallsiteInput {
                stable_key: interner.intern("go-semantic:callsite".to_string()),
                caller: "main.beta".to_string(),
                file: Some(file),
                span: Some(call_span.clone()),
            },
        )
        .expect("the span bucket has candidates");
        assert_eq!(matched.id, CallSiteId(2));

        // With no caller match the candidates stay both, and the `min_by_key` on
        // the resolved stable key decides.
        let tie_broken = core_callsite_for_go_semantic_callsite(
            &db,
            &join,
            &GoSemanticCallsiteInput {
                stable_key: interner.intern("go-semantic:callsite:unknown".to_string()),
                caller: "main.unknown".to_string(),
                file: Some(file),
                span: Some(call_span),
            },
        )
        .expect("the span bucket has candidates");
        assert_eq!(
            tie_broken.id,
            CallSiteId(2),
            "`call-site:aa-in-beta` sorts first"
        );

        // The function join keeps the same answers the scan gave.
        assert_eq!(
            core_function_for_go_semantic_function(&join, "main.beta"),
            Some(beta)
        );
        assert_eq!(
            core_function_for_go_semantic_function(&join, "main.absent"),
            None
        );
        assert_eq!(join.core_functions_named(file, "alpha").len(), 1);
        assert!(join.core_functions_named(file, "gamma").is_empty());
        assert_eq!(alpha, FunctionId::from_raw(0));
    }

    fn manifest() -> ProviderManifest {
        ProviderManifest {
            id: REFINED_CALLS_PROVIDER_ID,
            kind: ProviderKind::WholeRepoDerived,
            inputs: &[],
            outputs: &["refined_call_edges"],
            language_ids: &[],
            cache_policy: CachePolicy::InMemoryDerived,
            schema_versions: &[SchemaVersion {
                name: "refined-call-test",
                version: 1,
            }],
            precision_ceiling: PrecisionCeiling::SetupAware,
        }
    }

    fn snapshot() -> InputSnapshot {
        InputSnapshot {
            schema_version: "test".to_string(),
            files: Vec::new(),
            config: InputComponent {
                name: "config".to_string(),
                status: InputComponentStatus::Present,
                digest: Digest::absent(DigestKind::Config, "test"),
                detail: Vec::new(),
            },
            go_lifecycle: GoLifecycleSnapshot {
                components: Vec::new(),
            },
            ts_js_lifecycle: TsJsLifecycleSnapshot {
                components: Vec::new(),
            },
            rules: Vec::new(),
            models: Vec::new(),
            extensions: Vec::new(),
            tool_invocations: Vec::new(),
            provider_schemas: Vec::new(),
        }
    }

    fn provider_run(db: &mut LocalAnalysisDb) -> RefinedCallsProviderOutput {
        let upstream = Digest::absent(DigestKind::ProviderOutput, "test");
        derive_refined_calls_with_cache_stats(
            db,
            &snapshot(),
            &manifest(),
            upstream.clone(),
            upstream.clone(),
            upstream.clone(),
            upstream.clone(),
            upstream.clone(),
            upstream,
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
        )
    }

    fn complete_graph(dense_offset: u64, include_target_function: bool) -> LocalAnalysisDb {
        let mut db = LocalAnalysisDb::new();
        let file = db.add_file(
            "src/app.ts".into(),
            "src/app.ts".to_string(),
            "function caller() { callee(); }".to_string(),
        );
        for index in 0..dense_offset {
            db.push_function(FunctionFact::new(
                FunctionId::from_raw(0),
                file,
                format!("padding_{index}"),
                Span::point(file, 1, 1),
                Language::TypeScript,
                false,
                false,
                1,
                Vec::new(),
            ));
        }
        let caller = db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            "caller".to_string(),
            Span::point(file, 1, 1),
            Language::TypeScript,
            false,
            true,
            1,
            Vec::new(),
        ));
        let target = if include_target_function {
            db.push_function(FunctionFact::new(
                FunctionId::from_raw(0),
                file,
                "callee".to_string(),
                Span::point(file, 1, 20),
                Language::TypeScript,
                false,
                true,
                1,
                Vec::new(),
            ))
        } else {
            FunctionId::from_raw(caller.0 + 1)
        };
        let site = CallSiteId(10 + dense_offset);
        let call_target = CallTargetId(20 + dense_offset);
        let symbol = SymbolId::from_raw(30 + dense_offset);
        let interner = db.stable_key_interner();
        db.replace_symbol_graph_facts(
            vec![SymbolFact::new(
                symbol,
                Language::TypeScript,
                "callee".to_string(),
                "callee".to_string(),
                SymbolKind::Function,
                SymbolNamespace::Value,
                Some(file),
                None,
                None,
                None,
                Some(Span::point(file, 1, 20)),
                false,
                interner.intern("symbol:callee"),
                SymbolPrecision::ExactLocal,
            )],
            Vec::new(),
            Vec::new(),
        );
        db.replace_call_facts(CallOutput {
            sites: vec![CallSiteFact {
                in_throw: false,
                id: site,
                language: Language::TypeScript,
                file,
                caller,
                owner_symbol: None,
                body: MirBodyId(dense_offset),
                operation: MirOpId(dense_offset),
                span: Span::point(file, 1, 21),
                kind: CallSyntaxKind::Function,
                callee: CallCallee::Identifier {
                    reference: None,
                    name: "callee".to_string(),
                },
                receiver: None,
                arguments: Vec::new(),
                result: None,
                status: CallTargetStatus::Resolved,
                precision: CallPrecision::Exact,
                stable_key: interner.intern("call-site:caller-to-callee"),
            }],
            targets: vec![CallTargetFact {
                id: call_target,
                site,
                caller,
                target_function: Some(target),
                target_symbol: Some(symbol),
                synthetic_target: None,
                edge_kind: CallEdgeKind::Direct,
                algorithm: CallAlgorithm::DirectReference,
                status: CallTargetStatus::Resolved,
                reason: None,
                provenance: CallProvenance::Native,
                precision: CallPrecision::Exact,
                stable_key: interner.intern("call-target:caller-to-callee"),
            }],
            unresolved: Vec::new(),
        })
        .expect("complete call graph");
        db
    }

    /// A candidate the Go frontend found for an interface or function-value
    /// call by analysing which values reach it may be called; a callee the call
    /// names must be.
    #[test]
    fn analysis_found_go_targets_are_may_edges_and_named_callees_must_edges() {
        use crate::analysis_neutral::calls::facts::{
            CallEdgeKind, CallPrecision, CallProvenance, CallTargetStatus,
        };
        let interner = crate::internal_core::StableKeyInterner::default();
        let target = |algorithm, status| CallTargetFact {
            id: CallTargetId(0),
            site: CallSiteId(0),
            caller: FunctionId::from_raw(0),
            target_function: Some(FunctionId::from_raw(1)),
            target_symbol: None,
            synthetic_target: None,
            edge_kind: CallEdgeKind::Direct,
            algorithm,
            status,
            reason: None,
            provenance: CallProvenance::Native,
            precision: CallPrecision::SetupAware,
            stable_key: interner.intern("call-target"),
        };
        for algorithm in [
            CallAlgorithm::GoVta,
            CallAlgorithm::GoCha,
            CallAlgorithm::GoRta,
        ] {
            assert_eq!(
                confidence_for_target(&target(algorithm, CallTargetStatus::Resolved)),
                RefinedCallConfidence::Medium
            );
        }
        for algorithm in [CallAlgorithm::GoStatic, CallAlgorithm::DirectReference] {
            assert_eq!(
                confidence_for_target(&target(algorithm, CallTargetStatus::Resolved)),
                RefinedCallConfidence::High
            );
        }
        assert_eq!(
            confidence_for_target(&target(CallAlgorithm::GoVta, CallTargetStatus::Unreachable)),
            RefinedCallConfidence::Low
        );
    }

    #[test]
    fn provider_digest_is_invariant_to_production_graph_dense_id_remapping() {
        let mut first_db = complete_graph(0, true);
        let mut remapped_db = complete_graph(100, true);

        let first = provider_run(&mut first_db);
        let remapped = provider_run(&mut remapped_db);

        assert!(first.output_digest.is_some());
        assert!(remapped.output_digest.is_some());
        assert_ne!(
            first_db.refined_call_edges()[0].site,
            remapped_db.refined_call_edges()[0].site
        );
        assert_eq!(first.output_digest, remapped.output_digest);
        assert_eq!(
            first_db.resolve_stable_key(first_db.refined_call_edges()[0].stable_key),
            remapped_db.resolve_stable_key(remapped_db.refined_call_edges()[0].stable_key)
        );
    }

    #[test]
    fn provider_rejects_dangling_relation_without_publishing_digest() {
        let mut db = complete_graph(0, false);

        let output = provider_run(&mut db);

        assert!(output.output_digest.is_none());
        assert!(matches!(
            output.execution,
            ProviderExecution::Failed {
                stage: ProviderFailureStage::Validation,
                reason: ProviderFailureReason::ValidationRejected,
            }
        ));
        assert!(
            output
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.message.contains("dangling Function relation") })
        );
        assert!(db.refined_call_edges().is_empty());
    }
}
