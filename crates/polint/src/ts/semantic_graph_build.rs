//! Population pass for `polint.semantic_graph`.
//!
//! [`build_semantic_graph`] projects a real-but-minimal semantic graph from the
//! already-available v1.2 fact families — functions, packages, scopes, call sites,
//! and values — emitting nodes, `Call`/`MemberOf` edges, and
//! `CopyEdge`/`CallConstraint` constraints, plus the private TS object-model
//! rows as `Alloc`/`FieldStore`/`FieldLoad`/receiver constraints and accepted
//! adaptation-model facts as `ModelEdge` constraints. It is a
//! **read-only projection**: it reads `db` and returns a fresh
//! [`SemanticGraphOutput`] without mutating upstream fact families. All
//! node, edge, and constraint stable keys are composed from referenced stable
//! identities through the length-prefixed recipe, never run-local dense IDs; dense
//! IDs are assigned later by `normalized()`.
//!
//! `TypeConstraint` is intentionally not emitted by this minimal pass.

#[cfg(feature = "lang-typescript")]
use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[cfg(feature = "lang-typescript")]
use oxc_allocator::Allocator;
#[cfg(all(test, feature = "eval"))]
use oxc_semantic::SemanticBuilder;
#[cfg(feature = "lang-typescript")]
use rayon::prelude::*;

use crate::analysis_api::FactFamily;
#[cfg(any(feature = "lang-typescript", all(test, feature = "eval")))]
use crate::analysis_api::SourceFile;
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::adaptation::store::AdaptationModelStore;
use crate::analysis_neutral::ids::{ObjectTokenId, PlaceId, SemanticNodeId};
use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::semantic_graph::build::TS_DIRECT_BINDING_ORIGIN;
use crate::analysis_neutral::semantic_graph::build::{node_key_from_identity, place_node_key};
use crate::analysis_neutral::semantic_graph::constraints::ConstraintKind;
#[cfg(all(test, feature = "lang-typescript"))]
use crate::analysis_neutral::semantic_graph::facts::SemanticPrecision;
use crate::analysis_neutral::semantic_graph::facts::{EdgeKind, NodeKind};
use crate::analysis_neutral::semantic_graph::store::{LibraryCall, SemanticGraphOutput};
use crate::analysis_neutral::stable_key::semantic_stable_key;
use crate::internal_core::{FileId, FunctionId, ResolvedImportId, StableKeyInterner};
use crate::ts::binding::direct::{
    ModuleBindingIndex, TsDirectBindingModuleFile, TsDirectBindingModuleInput,
};
use crate::ts::binding::facts::{TsDirectBindingFact, TsDirectBindingKind, TsDirectBindingStatus};
use crate::ts::binding::store::TsDirectBindingOutput;
#[cfg(all(test, feature = "lang-typescript"))]
use crate::ts::inventory::extract::extract_ts_inventory;
#[cfg(all(test, feature = "eval"))]
use crate::ts::inventory::extract::{
    extract_ts_inventory_from_program, mark_inventory_partial_ast,
};
use crate::ts::inventory::store::TsInventoryOutput;
use crate::ts::object_model::facts::{
    TsObjectModelStatus, TsPropertyKey, TsPropertyReadFact, TsPropertyWriteFact,
    TsReceiverBindingFact,
};
use crate::ts::object_model::store::TsObjectModelOutput;
#[cfg(feature = "lang-typescript")]
use crate::ts::parse::parse_ts_file;
#[cfg(all(test, feature = "eval"))]
use crate::ts::scope::extract::{extract_ts_scope_from_program, mark_scope_partial_ast};
use crate::ts::scope::store::TsScopeOutput;

mod value_flow;
pub(crate) use value_flow::{
    FunctionHandle, TsCapturedCallsite, TsCapturedFile, TsCapturedFunction, TsRequestResolution,
    TsValueFlowProjectionCapture, ValueFlowFileInput, ValueFlowProjectionHost,
    project_value_flows_shared, should_retain_base_constraint,
};

/// Prepared TS/JS stitched package-graph projection passed into
/// `polint.semantic_graph` so checks normalize and solve once on the real DB
/// interner without running standalone TS direct-binding/object-model/flow extraction.
#[cfg(feature = "lang-typescript")]
pub(crate) struct PreparedTsPackageGraphProjection {
    pub(crate) graphs: Vec<(
        String,
        Arc<crate::ts::points_to::package_graph::TsPackageGraph>,
    )>,
    pub(crate) graph_keys: Vec<(String, crate::analysis_neutral::package_graph::GraphKey)>,
    pub(crate) link_digest: String,
    pub(crate) projection: crate::ts::points_to::package_graph::ProjectedStitch,
}

#[cfg(not(feature = "lang-typescript"))]
pub(crate) struct PreparedTsPackageGraphProjection;

#[cfg(all(test, feature = "lang-typescript"))]
thread_local! {
    static TS_DIRECT_BINDING_COLLECTION_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(all(test, feature = "lang-typescript"))]
pub(crate) fn take_ts_direct_binding_collection_calls_for_test() -> usize {
    TS_DIRECT_BINDING_COLLECTION_CALLS.with(|count| count.replace(0))
}

/// Projects a semantic graph using a prepared TS/JS package-graph stitch instead
/// of re-running TS direct bindings, object-model extraction, and standalone TS
/// value-flow lowering.
///
/// Requires an explicit bijection between covered TS functions/callsites in the
/// stitched graphs and in `db`, and preserves non-TS nodes, call edges, member
/// edges, Go facts, and root adaptation models. Any unresolved or inconsistent
/// mapping returns `Err` so the caller can fall back before mutating `db`.
#[cfg(feature = "lang-typescript")]
pub(crate) fn build_semantic_graph_with_prepared_ts_projection<H: AnalysisHost>(
    db: &H,
    prepared: &PreparedTsPackageGraphProjection,
    adaptation_models: &AdaptationModelStore,
    project_additional_facts: fn(
        &H,
        &mut crate::analysis_neutral::semantic_graph::build::SemanticGraphBuilder,
    ),
    excluded_language: Option<crate::internal_core::Language>,
) -> Result<SemanticGraphOutput, String> {
    use crate::analysis_neutral::ids::CallSiteId;
    use crate::analysis_neutral::package_graph::NodeRole;

    let projection = &prepared.projection;
    if projection.nodes.len() != projection.node_roles.len() {
        return Err(format!(
            "projected node/role length mismatch: {} vs {}",
            projection.nodes.len(),
            projection.node_roles.len()
        ));
    }
    if projection.global.len() != prepared.graphs.len() {
        return Err(format!(
            "projected package map length mismatch: {} vs {}",
            projection.global.len(),
            prepared.graphs.len()
        ));
    }

    let interner_handle = db.stable_key_interner();
    let interner = &interner_handle;
    let mut builder = GraphBuilder::default();
    if let Some(language) = excluded_language {
        builder.inner.exclude_language(language);
    }

    builder.project_nodes(db);

    let file_by_path: BTreeMap<&str, FileId> = db
        .files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .map(|file| (file.relative_path.as_str(), file.id))
        .collect();
    let mut covered_files = BTreeSet::new();
    for (pkg_name, graph) in &prepared.graphs {
        for file_boundary in &graph.boundary.language.files {
            let whole_path = qualify_package_file_path(pkg_name, &file_boundary.path);
            let Some(&file_id) = file_by_path.get(whole_path.as_str()) else {
                return Err(format!(
                    "prepared package `{pkg_name}` references TS/JS file `{whole_path}` absent from DB"
                ));
            };
            if !covered_files.insert(file_id) {
                return Err(format!(
                    "TS/JS file `{whole_path}` covered by multiple prepared packages"
                ));
            }
        }
    }
    if covered_files.len() != file_by_path.len() {
        return Err(format!(
            "prepared package graphs cover {} of {} TS/JS files in DB",
            covered_files.len(),
            file_by_path.len()
        ));
    }

    builder
        .inner
        .project_call_edges_and_constraints_excluding(db, &covered_files);
    project_additional_facts(db, &mut builder.inner);
    builder.project_member_of_edges(db);
    builder
        .inner
        .project_value_constraints_excluding(db, &covered_files);

    let mut db_functions: BTreeMap<(FileId, u32, u32, &str), VecDeque<FunctionId>> =
        BTreeMap::new();
    for function in db.functions() {
        if !function.language.is_ts_family() || !covered_files.contains(&function.file) {
            continue;
        }
        db_functions
            .entry((
                function.file,
                function.span.start_byte,
                function.span.end_byte,
                function.name.as_str(),
            ))
            .or_default()
            .push_back(function.id);
    }

    let mut proj_to_db: Vec<Option<SemanticNodeId>> = vec![None; projection.nodes.len()];
    let mut proj_fn_to_db_fn: BTreeMap<SemanticNodeId, FunctionId> = BTreeMap::new();

    for (pkg_idx, (pkg_name, graph)) in prepared.graphs.iter().enumerate() {
        let mut fn_order: Vec<usize> = (0..graph.functions.len()).collect();
        fn_order.sort_by(|&a, &b| {
            let fa = &graph.functions[a];
            let fb = &graph.functions[b];
            fa.identity
                .path
                .cmp(&fb.identity.path)
                .then_with(|| fa.start.cmp(&fb.start))
                .then_with(|| fa.end.cmp(&fb.end))
                .then_with(|| fa.name.cmp(&fb.name))
                .then_with(|| fa.identity.ordinal.cmp(&fb.identity.ordinal))
                .then_with(|| fa.node.cmp(&fb.node))
        });
        for idx in fn_order {
            let func = &graph.functions[idx];
            let whole_path = qualify_package_file_path(pkg_name, &func.identity.path);
            let Some(&file_id) = file_by_path.get(whole_path.as_str()) else {
                return Err(format!(
                    "prepared function `{}` in `{pkg_name}` references unknown file `{whole_path}`",
                    func.name
                ));
            };
            let Some(db_fn_id) = db_functions
                .get_mut(&(file_id, func.start, func.end, func.name.as_str()))
                .and_then(VecDeque::pop_front)
            else {
                return Err(format!(
                    "prepared function `{}` at `{whole_path}:{}..{}` has no matching DB function",
                    func.name, func.start, func.end
                ));
            };
            let Some(db_fn_node) = builder.inner.function_node(db_fn_id) else {
                return Err(format!(
                    "DB function {db_fn_id:?} missing projected semantic node"
                ));
            };
            let Some(&p_node) = projection.global[pkg_idx].get(func.node as usize) else {
                return Err(format!(
                    "prepared function node {} in `{pkg_name}` out of bounds",
                    func.node
                ));
            };
            let p_idx = usize::try_from(p_node.0)
                .map_err(|_| format!("projected node id {:?} overflows usize", p_node))?;
            if projection.node_roles.get(p_idx) != Some(&NodeRole::Function) {
                return Err(format!(
                    "projected node {p_idx} for function `{}` has role {:?}, expected Function",
                    func.name,
                    projection.node_roles.get(p_idx)
                ));
            }
            if proj_to_db[p_idx].replace(db_fn_node).is_some() {
                return Err(format!(
                    "duplicate function mapping for projected node {p_idx}"
                ));
            }
            proj_fn_to_db_fn.insert(p_node, db_fn_id);
        }
    }
    let unmatched_functions: usize = db_functions.values().map(VecDeque::len).sum();
    if unmatched_functions > 0 {
        return Err(format!(
            "{unmatched_functions} DB TS/JS function(s) were not matched by prepared package graphs"
        ));
    }

    let mut db_callsites: BTreeMap<(FileId, u32, u32, FunctionId), VecDeque<CallSiteId>> =
        BTreeMap::new();
    for site in db.call_sites() {
        if !site.language.is_ts_family() || !covered_files.contains(&site.file) {
            continue;
        }
        db_callsites
            .entry((
                site.file,
                site.span.start_byte,
                site.span.end_byte,
                site.caller,
            ))
            .or_default()
            .push_back(site.id);
    }

    for (pkg_idx, (pkg_name, graph)) in prepared.graphs.iter().enumerate() {
        let local_fn_path: foldhash::HashMap<u32, &str> = graph
            .functions
            .iter()
            .map(|func| (func.node, func.identity.path.as_str()))
            .collect();
        let mut site_records = Vec::with_capacity(graph.callsites.len());
        for (idx, site) in graph.callsites.iter().enumerate() {
            let Some(&caller_p_node) = projection.global[pkg_idx].get(site.caller as usize) else {
                return Err(format!(
                    "prepared callsite caller {} in `{pkg_name}` out of bounds",
                    site.caller
                ));
            };
            let Some(&caller_db_fn) = proj_fn_to_db_fn.get(&caller_p_node) else {
                return Err(format!(
                    "prepared callsite caller node {:?} in `{pkg_name}` was not mapped to a DB function",
                    caller_p_node
                ));
            };
            let Some(&inner_path) = local_fn_path.get(&site.caller) else {
                return Err(format!(
                    "prepared callsite caller {} in `{pkg_name}` missing from function table",
                    site.caller
                ));
            };
            let whole_path = qualify_package_file_path(pkg_name, inner_path);
            let Some(&file_id) = file_by_path.get(whole_path.as_str()) else {
                return Err(format!(
                    "prepared callsite in `{pkg_name}` references unknown file `{whole_path}`"
                ));
            };
            site_records.push((
                file_id,
                site.start,
                site.end,
                caller_db_fn,
                site.identity.ordinal,
                site.node,
                idx,
            ));
        }
        site_records.sort_unstable();
        for (file_id, start, end, caller_db_fn, _, _, idx) in site_records {
            let site = &graph.callsites[idx];
            let Some(db_site_id) = db_callsites
                .get_mut(&(file_id, start, end, caller_db_fn))
                .and_then(VecDeque::pop_front)
            else {
                return Err(format!(
                    "prepared callsite in `{pkg_name}` at file {file_id:?}:{start}..{end} (caller {caller_db_fn:?}) has no matching DB callsite"
                ));
            };
            let Some(db_site_node) = builder.inner.callsite_node(db_site_id) else {
                return Err(format!(
                    "DB callsite {db_site_id:?} missing projected semantic node"
                ));
            };
            let Some(&p_node) = projection.global[pkg_idx].get(site.node as usize) else {
                return Err(format!(
                    "prepared callsite node {} in `{pkg_name}` out of bounds",
                    site.node
                ));
            };
            let p_idx = usize::try_from(p_node.0)
                .map_err(|_| format!("projected node id {:?} overflows usize", p_node))?;
            if projection.node_roles.get(p_idx) != Some(&NodeRole::Callsite) {
                return Err(format!(
                    "projected node {p_idx} for callsite has role {:?}, expected Callsite",
                    projection.node_roles.get(p_idx)
                ));
            }
            if proj_to_db[p_idx].replace(db_site_node).is_some() {
                return Err(format!(
                    "duplicate callsite mapping for projected node {p_idx}"
                ));
            }
        }
    }
    let unmatched_callsites: usize = db_callsites.values().map(VecDeque::len).sum();
    if unmatched_callsites > 0 {
        return Err(format!(
            "{unmatched_callsites} DB TS/JS callsite(s) were not matched by prepared package graphs"
        ));
    }

    let mut bind_signature_node = |p_node: SemanticNodeId,
                                   expected_role: NodeRole,
                                   db_node: SemanticNodeId|
     -> Result<(), String> {
        let p_idx = usize::try_from(p_node.0)
            .map_err(|_| format!("signature projected node {:?} overflows usize", p_node))?;
        let Some(&role) = projection.node_roles.get(p_idx) else {
            return Err(format!("signature projected node {p_idx} out of bounds"));
        };
        if role != expected_role {
            return Err(format!(
                "signature projected node {p_idx} has role {role:?}, expected {expected_role:?}"
            ));
        }
        if let Some(existing) = proj_to_db[p_idx]
            && existing != db_node
        {
            return Err(format!(
                "conflicting signature mapping for projected node {p_idx}"
            ));
        }
        proj_to_db[p_idx] = Some(db_node);
        Ok(())
    };

    for (&p_fn_node, sig) in &projection.signatures {
        let Some(&db_fn_id) = proj_fn_to_db_fn.get(&p_fn_node) else {
            return Err(format!(
                "projected signature references unmapped function node {:?}",
                p_fn_node
            ));
        };
        let Some(db_fn_node) = builder.inner.function_node(db_fn_id) else {
            return Err(format!(
                "DB function {db_fn_id:?} missing projected node during signature binding"
            ));
        };
        let db_fn_key = interner.resolve(builder.inner.node_key_for(db_fn_node));
        for (&position, &p_param) in &sig.params {
            let pos_u8 = u8::try_from(position)
                .map_err(|_| format!("parameter position {position} exceeds u8"))?;
            let db_param = builder.intern_node(
                interner,
                NodeKind::FunctionParam(db_fn_id, pos_u8),
                node_key_from_identity("function_param", &format!("{db_fn_key}#{pos_u8}")),
            );
            bind_signature_node(p_param, NodeRole::FunctionParam, db_param)?;
        }
        if let Some(p_rest) = sig.rest {
            let db_rest = builder.intern_node(
                interner,
                NodeKind::FunctionRest(db_fn_id),
                node_key_from_identity("function_rest", &db_fn_key),
            );
            bind_signature_node(p_rest, NodeRole::FunctionRest, db_rest)?;
        }
        if let Some(p_this) = sig.this {
            let db_this = builder.intern_node(
                interner,
                NodeKind::FunctionThis(db_fn_id),
                node_key_from_identity("function_this", &db_fn_key),
            );
            bind_signature_node(p_this, NodeRole::FunctionThis, db_this)?;
        }
        if let Some(p_ret) = sig.ret {
            let db_ret = builder.intern_node(
                interner,
                NodeKind::FunctionReturn(db_fn_id),
                node_key_from_identity("function_return", &db_fn_key),
            );
            bind_signature_node(p_ret, NodeRole::FunctionReturn, db_ret)?;
        }
    }

    let mut referenced = vec![false; projection.nodes.len()];
    for entry in &projection.constraints {
        for node in entry.kind.referenced_nodes() {
            let idx = usize::try_from(node.0)
                .map_err(|_| format!("constraint node {:?} overflows usize", node))?;
            let Some(slot) = referenced.get_mut(idx) else {
                return Err(format!("constraint node {idx} out of bounds"));
            };
            *slot = true;
        }
    }

    let mut unmapped_referenced = Vec::new();
    for (p_idx, mapped) in proj_to_db.iter().enumerate() {
        if mapped.is_some() {
            continue;
        }
        match projection.node_roles[p_idx] {
            NodeRole::Function | NodeRole::Callsite => {
                return Err(format!(
                    "unmapped {:?} node {p_idx} (`{}`) in prepared projection",
                    projection.node_roles[p_idx], projection.nodes[p_idx]
                ));
            }
            _ => {
                if referenced[p_idx] {
                    unmapped_referenced.push(p_idx);
                }
            }
        }
    }
    unmapped_referenced.sort_by(|&a, &b| projection.nodes[a].cmp(&projection.nodes[b]));

    let mut next_place = builder.inner.next_place_id();
    let mut next_object = builder.inner.next_object_token_id();
    for p_idx in unmapped_referenced {
        let qualified = projection.nodes[p_idx].as_ref();
        let db_node = match projection.node_roles[p_idx] {
            NodeRole::AbstractObject => {
                let token = ObjectTokenId(next_object);
                next_object += 1;
                builder.intern_node(
                    interner,
                    NodeKind::AbstractObject(token),
                    node_key_from_identity("package_graph_object", qualified),
                )
            }
            NodeRole::Place => {
                let place = PlaceId(next_place);
                next_place += 1;
                builder.intern_node(
                    interner,
                    NodeKind::Place(place),
                    node_key_from_identity("package_graph_place", qualified),
                )
            }
            other => {
                return Err(format!(
                    "referenced unmapped projected node {p_idx} (`{qualified}`) has unsupported role {other:?}"
                ));
            }
        };
        proj_to_db[p_idx] = Some(db_node);
    }

    let mut remapped_constraints = Vec::with_capacity(projection.constraints.len());
    for entry in &projection.constraints {
        for node in entry.kind.referenced_nodes() {
            let idx = node.0 as usize;
            if proj_to_db[idx].is_none() {
                return Err(format!(
                    "constraint `{}` references unmapped projected node {idx}",
                    entry.key
                ));
            }
        }
        let mut kind = entry.kind.clone();
        kind.remap_nodes(|node| proj_to_db[node.0 as usize].expect("verified mapped node"));
        remapped_constraints.push(crate::analysis_neutral::package_graph::ConstraintEntry {
            kind,
            status: entry.status,
            precision: entry.precision,
            key: entry.key.clone(),
        });
    }
    remapped_constraints.par_sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.cmp(b)));
    remapped_constraints.dedup();

    let raw_constraints = remapped_constraints
        .into_iter()
        .map(|entry| (entry.kind, entry.status, entry.precision, entry.key))
        .collect();
    builder
        .inner
        .push_raw_constraints(interner, raw_constraints);

    for call in &projection.library_calls {
        let file = *file_by_path
            .get(call.file.as_str())
            .ok_or_else(|| format!("library call in unknown file `{}`", call.file))?;
        let run = call.run.map(|node| {
            let function = proj_fn_to_db_fn.get(&node).copied();
            function
                .ok_or_else(|| format!("library call `{}` runs an unmapped function", call.name))
        });
        builder.library_calls.push(LibraryCall {
            file,
            span: call.span,
            name: call.name.clone(),
            run: run.transpose()?,
        });
    }

    builder.project_adaptation_models(interner, adaptation_models);
    Ok(builder.into_output())
}

#[cfg(feature = "lang-typescript")]
fn qualify_package_file_path(package: &str, inner_path: &str) -> String {
    if package == "." {
        inner_path.to_string()
    } else {
        format!("{package}/{inner_path}")
    }
}

/// Projects a real-but-minimal semantic graph from already-stored v1.2 facts.
///
/// Reads `db` only; the returned [`SemanticGraphOutput`] is the sole new artifact.
/// Dense IDs are not assigned here: every node, edge, and constraint is emitted with
/// the default dense ID and a composed stable key. The caller runs `normalized()` and
/// `SemanticGraphStore::from_output` to sort by stable key and assign dense IDs.
#[cfg(all(test, feature = "lang-typescript"))]
pub(crate) fn build_semantic_graph(db: &(impl AnalysisHost + Sync)) -> SemanticGraphOutput {
    let ts_direct_bindings = collect_ts_direct_binding_collection(db);
    build_semantic_graph_with_ts_direct_binding_collection(
        db,
        &ts_direct_bindings,
        no_additional_projection,
        None,
    )
}

pub(crate) fn build_semantic_graph_with_ts_direct_binding_collection<H: AnalysisHost>(
    db: &H,
    ts_direct_bindings: &TsDirectBindingCollection,
    project_additional_facts: fn(
        &H,
        &mut crate::analysis_neutral::semantic_graph::build::SemanticGraphBuilder,
    ),
    excluded_language: Option<crate::internal_core::Language>,
) -> SemanticGraphOutput {
    build_semantic_graph_with_ts_direct_binding_collection_and_capture(
        db,
        ts_direct_bindings,
        &AdaptationModelStore::default(),
        project_additional_facts,
        excluded_language,
        None,
    )
}

pub(crate) fn build_semantic_graph_with_ts_direct_binding_collection_and_capture<
    H: AnalysisHost,
>(
    db: &H,
    ts_direct_bindings: &TsDirectBindingCollection,
    adaptation_models: &AdaptationModelStore,
    project_additional_facts: fn(
        &H,
        &mut crate::analysis_neutral::semantic_graph::build::SemanticGraphBuilder,
    ),
    excluded_language: Option<crate::internal_core::Language>,
    capture: Option<&mut TsValueFlowProjectionCapture>,
) -> SemanticGraphOutput {
    build_semantic_graph_with_inputs(
        db,
        ts_direct_bindings.bindings(),
        adaptation_models,
        ts_direct_bindings.object_model(),
        Some(ts_direct_bindings.analyses.as_slice()),
        project_additional_facts,
        excluded_language,
        capture,
    )
}

#[cfg(all(test, feature = "lang-typescript"))]
pub(crate) fn build_semantic_graph_with_ts_direct_bindings(
    db: &impl AnalysisHost,
    ts_direct_bindings: &[TsDirectBindingFact],
) -> SemanticGraphOutput {
    build_semantic_graph_with_ts_direct_bindings_and_adaptation_models(
        db,
        ts_direct_bindings,
        &AdaptationModelStore::default(),
    )
}

#[cfg(all(test, feature = "lang-typescript"))]
pub(crate) fn build_semantic_graph_with_ts_direct_bindings_and_adaptation_models(
    db: &impl AnalysisHost,
    ts_direct_bindings: &[TsDirectBindingFact],
    adaptation_models: &AdaptationModelStore,
) -> SemanticGraphOutput {
    build_semantic_graph_with_inputs(
        db,
        ts_direct_bindings,
        adaptation_models,
        &TsObjectModelOutput::default(),
        None,
        no_additional_projection,
        None,
        None,
    )
}

pub(crate) fn build_semantic_graph_with_ts_direct_binding_collection_and_adaptation_models<
    H: AnalysisHost,
>(
    db: &H,
    ts_direct_bindings: &TsDirectBindingCollection,
    adaptation_models: &AdaptationModelStore,
    project_additional_facts: fn(
        &H,
        &mut crate::analysis_neutral::semantic_graph::build::SemanticGraphBuilder,
    ),
    excluded_language: Option<crate::internal_core::Language>,
) -> SemanticGraphOutput {
    build_semantic_graph_with_ts_direct_binding_collection_and_capture(
        db,
        ts_direct_bindings,
        adaptation_models,
        project_additional_facts,
        excluded_language,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal semantic graph builder threads explicit side inputs and optional package capture"
)]
fn build_semantic_graph_with_inputs<H: AnalysisHost>(
    db: &H,
    ts_direct_bindings: &[TsDirectBindingFact],
    adaptation_models: &AdaptationModelStore,
    object_model: &TsObjectModelOutput,
    ts_analyses: Option<&[TsFileAnalysis]>,
    project_additional_facts: fn(
        &H,
        &mut crate::analysis_neutral::semantic_graph::build::SemanticGraphBuilder,
    ),
    excluded_language: Option<crate::internal_core::Language>,
    mut capture: Option<&mut TsValueFlowProjectionCapture>,
) -> SemanticGraphOutput {
    let interner_handle = db.stable_key_interner();
    let interner = &interner_handle;
    let mut builder = GraphBuilder::default();
    if let Some(language) = excluded_language {
        builder.inner.exclude_language(language);
    }

    builder.project_nodes(db);
    builder.project_call_edges_and_constraints(db);
    project_additional_facts(db, &mut builder.inner);
    let direct = TsDirectBindingNodeContext::new(db, &builder);
    builder.project_ts_direct_bindings(db, ts_direct_bindings, &direct);
    builder.project_ts_object_model(db, object_model, direct);
    builder.project_adaptation_models(interner, adaptation_models);
    builder.project_member_of_edges(db);
    builder.project_value_constraints(db);
    let places = builder.project_ts_function_places(db);
    builder.project_ts_value_flows(db, ts_analyses, places, capture.as_deref_mut());
    if let Some(capture) = capture {
        capture.node_keys = builder.inner.node_keys();
    }
    // TypeConstraint intentionally emits zero rows in this pass (see module docs).
    // The base places for access-path projections are already projected as nodes
    // above.

    builder.into_output()
}

#[cfg(all(test, feature = "lang-typescript"))]
fn no_additional_projection(
    _db: &impl AnalysisHost,
    _builder: &mut crate::analysis_neutral::semantic_graph::build::SemanticGraphBuilder,
) {
}

pub(crate) use crate::ts::semantic_graph::TsFileAnalysis;

#[cfg(all(test, feature = "eval"))]
struct TsBindingFileAnalysis {
    file: FileId,
    inventory: TsInventoryOutput,
    scope: TsScopeOutput,
}

trait TsDirectBindingAnalysis {
    fn file(&self) -> FileId;
    fn inventory(&self) -> &TsInventoryOutput;
    fn scope(&self) -> &TsScopeOutput;
}

impl TsDirectBindingAnalysis for TsFileAnalysis {
    fn file(&self) -> FileId {
        self.file
    }

    fn inventory(&self) -> &TsInventoryOutput {
        &self.inventory
    }

    fn scope(&self) -> &TsScopeOutput {
        &self.scope
    }
}

#[cfg(all(test, feature = "eval"))]
impl TsDirectBindingAnalysis for TsBindingFileAnalysis {
    fn file(&self) -> FileId {
        self.file
    }

    fn inventory(&self) -> &TsInventoryOutput {
        &self.inventory
    }

    fn scope(&self) -> &TsScopeOutput {
        &self.scope
    }
}

pub(crate) struct TsDirectBindingCollection {
    output: TsDirectBindingOutput,
    analyses: Vec<TsFileAnalysis>,
    object_model: TsObjectModelOutput,
}

impl TsDirectBindingCollection {
    pub(crate) fn output(&self) -> &TsDirectBindingOutput {
        &self.output
    }

    pub(crate) fn bindings(&self) -> &[TsDirectBindingFact] {
        &self.output.bindings
    }

    /// Every file's object-model rows, in file order.
    pub(crate) fn object_model(&self) -> &TsObjectModelOutput {
        &self.object_model
    }

    /// Gives the object-model rows away once nothing reads the collection.
    pub(crate) fn into_object_model(self) -> TsObjectModelOutput {
        self.object_model
    }

    /// Moves the object-model rows and per-file pre-copy value flows out once
    /// semantic-graph projection finishes, avoiding any clone of the flows.
    pub(crate) fn into_object_model_and_value_flows(
        self,
    ) -> (
        TsObjectModelOutput,
        Vec<(FileId, crate::ts::constraints::TsValueFlows)>,
    ) {
        let flows = self
            .analyses
            .into_iter()
            .map(|analysis| (analysis.file, analysis.value_flows))
            .collect();
        (self.object_model, flows)
    }
}

pub(crate) fn collect_ts_direct_binding_collection(
    db: &(impl AnalysisHost + Sync),
) -> TsDirectBindingCollection {
    #[cfg(all(test, feature = "lang-typescript"))]
    TS_DIRECT_BINDING_COLLECTION_CALLS.with(|count| count.set(count.get() + 1));
    let mut analyses = collect_ts_file_analyses(db);
    let output = collect_ts_direct_bindings_from_analyses(db, &analyses);
    // The rows are moved out of the per-file analyses, in file order, into the
    // one list the graph build reads and the database then stores. Nothing
    // reads a file's own object model after this point.
    let mut object_model = TsObjectModelOutput::default();
    for analysis in &mut analyses {
        let file = std::mem::take(&mut analysis.object_model);
        object_model.allocations.extend(file.allocations);
        object_model.property_writes.extend(file.property_writes);
        object_model.property_reads.extend(file.property_reads);
        object_model
            .receiver_bindings
            .extend(file.receiver_bindings);
        object_model.prototype_links.extend(file.prototype_links);
    }
    TsDirectBindingCollection {
        output,
        analyses,
        object_model,
    }
}

#[cfg(all(test, feature = "eval"))]
pub(crate) fn collect_ts_direct_bindings(db: &impl AnalysisHost) -> TsDirectBindingOutput {
    let analyses = collect_ts_binding_file_analyses(db);
    collect_ts_direct_bindings_from_analyses(db, &analyses)
}

#[cfg(feature = "lang-typescript")]
fn collect_ts_file_analyses(db: &(impl AnalysisHost + Sync)) -> Vec<TsFileAnalysis> {
    let interner = db.stable_key_interner();
    let files = db
        .files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .collect::<Vec<_>>();
    // An Oxc tree cannot cross threads, so each file is analyzed on the thread
    // that parses it using a standalone task-local interner; the local keys
    // are folded back into the shared interner in deterministic file order.
    let per_file = files
        .par_iter()
        .with_min_len(if SourceFile::small_batch(&files) {
            files.len().max(1)
        } else {
            1
        })
        .map(|file| {
            let arena = Allocator::default();
            let parsed = parse_ts_file(&arena, file);
            let local_interner = StableKeyInterner::default();
            let analysis =
                crate::ts::semantic_graph::analyze_parsed_ts_file(&local_interner, file, &parsed);
            (analysis, local_interner)
        })
        .collect::<Vec<_>>();
    per_file
        .into_iter()
        .map(|(mut analysis, local_interner)| {
            let remap = interner.absorb_local(local_interner);
            if !remap.is_empty() {
                analysis.inventory.remap_stable_keys(&remap);
                analysis.scope.remap_stable_keys(&remap);
                analysis.object_model.remap_stable_keys(&remap);
            }
            analysis
        })
        .collect()
}

#[cfg(not(feature = "lang-typescript"))]
fn collect_ts_file_analyses(db: &(impl AnalysisHost + Sync)) -> Vec<TsFileAnalysis> {
    let interner = db.stable_key_interner();
    db.files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .map(|file| crate::ts::semantic_graph::analyze_ts_file(&interner, file))
        .collect()
}

#[cfg(all(test, feature = "eval"))]
fn collect_ts_binding_file_analyses(db: &impl AnalysisHost) -> Vec<TsBindingFileAnalysis> {
    let interner = db.stable_key_interner();
    db.files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .map(|file| analyze_ts_binding_file(&interner, file))
        .collect()
}

#[cfg(all(test, feature = "eval"))]
fn analyze_ts_binding_file(
    interner: &StableKeyInterner,
    file: &SourceFile,
) -> TsBindingFileAnalysis {
    let source = file.source.as_ref();
    let allocator = Allocator::default();
    let parsed = parse_ts_file(&allocator, file);

    if parsed.is_catastrophic() {
        return TsBindingFileAnalysis {
            file: file.id,
            inventory: TsInventoryOutput::default(),
            scope: TsScopeOutput::default(),
        };
    }

    let semantic = SemanticBuilder::new().build(parsed.program()).semantic;
    let nodes = semantic.nodes();
    let mut inventory =
        extract_ts_inventory_from_program(interner, file, source, parsed.program(), nodes)
            .normalized(interner);
    let mut scope = extract_ts_scope_from_program(
        interner,
        file,
        source,
        parsed.program(),
        semantic.scoping(),
        nodes,
    )
    .normalized(interner);
    if !parsed.fully_parsed {
        mark_inventory_partial_ast(&mut inventory);
        mark_scope_partial_ast(&mut scope);
    }

    TsBindingFileAnalysis {
        file: file.id,
        inventory,
        scope,
    }
}

/// The resolved imports whose target file belongs to another package than the
/// importing file.
fn imports_across_packages(db: &impl AnalysisHost) -> BTreeSet<ResolvedImportId> {
    let package = |file: FileId| {
        db.file(file)
            .map(|file| install_of(&file.relative_path).0.to_string())
    };
    let module_files = db
        .module_nodes()
        .iter()
        .filter_map(|node| Some((node.id, node.file?)))
        .collect::<BTreeMap<_, _>>();
    db.resolved_imports()
        .iter()
        .filter(|resolved| {
            resolved
                .target_node
                .and_then(|node| module_files.get(&node))
                .is_some_and(|&target| package(target) != package(resolved.from_file))
        })
        .map(|resolved| resolved.id)
        .collect()
}

fn collect_ts_direct_bindings_from_analyses<A: TsDirectBindingAnalysis>(
    db: &impl AnalysisHost,
    analyses: &[A],
) -> TsDirectBindingOutput {
    if analyses.is_empty() {
        return TsDirectBindingOutput::default();
    }

    let analysis_by_file = analyses
        .iter()
        .enumerate()
        .map(|(index, analysis)| (analysis.file(), index))
        .collect::<BTreeMap<_, _>>();
    let module_files = db
        .module_nodes()
        .iter()
        .filter_map(|node| {
            let file = node.file?;
            let analysis = analyses.get(*analysis_by_file.get(&file)?)?;
            Some(TsDirectBindingModuleFile {
                module_node: node.id,
                inventory: analysis.inventory(),
                scope: analysis.scope(),
            })
        })
        .collect::<Vec<_>>();
    let module_input = TsDirectBindingModuleInput {
        imports: db.imports(),
        resolved_imports: db.resolved_imports(),
        module_nodes: db.module_nodes(),
        module_files: &module_files,
    };

    let mut bindings = Vec::new();
    let interner = db.stable_key_interner();
    let modules = ModuleBindingIndex::new(&module_input);
    for analysis in analyses {
        let output = modules.resolve(&interner, analysis.inventory(), analysis.scope());
        bindings.extend(output.bindings);
    }

    TsDirectBindingOutput { bindings }.normalized(&interner)
}

/// Accumulates pre-normalization nodes/edges/constraints plus the lookup maps that
/// translate a referenced domain identity to its pre-sort [`SemanticNodeId`]. The
/// pre-sort IDs are just insertion handles; `normalized()` reassigns the persisted
/// dense IDs after the stable-key sort.
#[derive(Default)]
struct GraphBuilder {
    inner: crate::analysis_neutral::semantic_graph::build::SemanticGraphBuilder,
    library_calls: Vec<LibraryCall>,
}

struct FunctionPlaces {
    node: SemanticNodeId,
    this: SemanticNodeId,
    ret: SemanticNodeId,
}

impl GraphBuilder {
    fn intern_node(
        &mut self,
        interner: &StableKeyInterner,
        kind: NodeKind,
        stable_key_text: String,
    ) -> SemanticNodeId {
        self.inner.intern_node(interner, kind, stable_key_text)
    }

    fn push_edge(
        &mut self,
        interner: &StableKeyInterner,
        kind: EdgeKind,
        source: SemanticNodeId,
        target: SemanticNodeId,
    ) {
        self.inner.push_edge(interner, kind, source, target);
    }

    fn push_constraint(
        &mut self,
        interner: &StableKeyInterner,
        kind: ConstraintKind,
        identity: &str,
    ) {
        self.inner.push_constraint(interner, kind, identity);
    }

    fn project_nodes(&mut self, db: &impl AnalysisHost) {
        self.inner.project_nodes(db);
    }

    fn project_call_edges_and_constraints(&mut self, db: &impl AnalysisHost) {
        self.inner.project_call_edges_and_constraints(db);
    }

    fn project_adaptation_models(
        &mut self,
        interner: &StableKeyInterner,
        adaptation_models: &AdaptationModelStore,
    ) {
        self.inner
            .project_adaptation_models(interner, adaptation_models);
    }

    // -- TS direct binding constraints -------------------------------------

    fn project_ts_direct_bindings(
        &mut self,
        db: &impl AnalysisHost,
        bindings: &[TsDirectBindingFact],
        context: &TsDirectBindingNodeContext<'_>,
    ) {
        if bindings.is_empty() {
            return;
        }
        let interner_handle = db.stable_key_interner();
        let interner = &interner_handle;
        // Semantic-graph-only projection: TS direct binding rows emit
        // CopyEdge/CallConstraint rows here and do not create CallTargetFact rows.
        // The calls/refined-calls contract remains owned by analysis::calls; direct TS
        // bindings are not part of that fact family.
        let across_packages = imports_across_packages(db);
        for binding in bindings {
            if binding.status != TsDirectBindingStatus::Resolved {
                continue;
            }
            // A binding into another package is left to that package's
            // graph, as the package's own analysis leaves it.
            if binding
                .resolved_import
                .is_some_and(|import| across_packages.contains(&import))
            {
                continue;
            }
            let Some(callsite_node) =
                context.callsite_node_for_binding(&interner.resolve(binding.callsite_stable_key))
            else {
                continue;
            };
            self.inner.push_constraint_with_origin(
                interner,
                ConstraintKind::call_at(callsite_node),
                &interner.resolve(binding.stable_key),
                TS_DIRECT_BINDING_ORIGIN,
            );

            let Some(target_key) = binding
                .target_function_stable_key
                .map(|key| interner.resolve(key))
            else {
                continue;
            };
            let Some(target_node) = context.function_node_for_binding(&target_key) else {
                continue;
            };
            if direct_binding_emits_copy_edge(binding.kind) {
                self.inner.push_constraint_with_origin(
                    interner,
                    ConstraintKind::CopyEdge {
                        dst: callsite_node,
                        src: target_node,
                    },
                    &interner.resolve(binding.stable_key),
                    TS_DIRECT_BINDING_ORIGIN,
                );
            }
        }
    }

    // -- TS object-model constraints ---------------------------------------

    fn project_ts_object_model(
        &mut self,
        db: &impl AnalysisHost,
        object_model: &TsObjectModelOutput,
        direct: TsDirectBindingNodeContext<'_>,
    ) {
        // Every projection below walks one of these lists; without any rows there
        // is nothing to project, and the lookup context indexes every MIR place.
        if object_model.allocations.is_empty()
            && object_model.property_writes.is_empty()
            && object_model.property_reads.is_empty()
            && object_model.receiver_bindings.is_empty()
            && object_model.prototype_links.is_empty()
        {
            return;
        }
        let interner_handle = db.stable_key_interner();
        let interner = &interner_handle;
        let context = TsObjectModelNodeContext::new(interner, db, direct, object_model);

        for allocation in &object_model.allocations {
            if !is_lowerable_object_model_status(&allocation.status) {
                continue;
            }
            let allocation_key = interner.resolve(allocation.stable_key);
            let Some(dst) = context.allocation_place_node(interner, self, &allocation_key) else {
                continue;
            };
            let Some(object) = context.object_node(interner, self, &allocation_key) else {
                continue;
            };
            self.push_constraint(
                interner,
                ConstraintKind::Alloc { dst, object },
                &allocation_key,
            );
        }

        for write in &object_model.property_writes {
            if !is_lowerable_object_model_status(&write.status) {
                continue;
            }
            let base_object_key = interner.resolve(write.base_object_stable_key);
            let Some(base) = context.object_node(interner, self, &base_object_key) else {
                continue;
            };
            let Some(src) = context.property_write_source_node(interner, self, write) else {
                continue;
            };
            self.push_constraint(
                interner,
                ConstraintKind::FieldStore {
                    base,
                    field: property_field_label(&write.property_key),
                    src,
                },
                &interner.resolve(write.stable_key),
            );
        }

        for read in &object_model.property_reads {
            if !is_lowerable_object_model_status(&read.status) {
                continue;
            }
            let base_object_key = interner.resolve(read.base_object_stable_key);
            let Some(base) = context.object_node(interner, self, &base_object_key) else {
                continue;
            };
            let Some(dst) = context.property_read_destination_node(interner, self, read) else {
                continue;
            };
            self.push_constraint(
                interner,
                ConstraintKind::FieldLoad {
                    dst,
                    base,
                    field: property_field_label(&read.property_key),
                },
                &interner.resolve(read.stable_key),
            );
            if let Some(callsite) = context.callsite_node(
                read.callsite_stable_key
                    .map(|key| interner.resolve(key))
                    .as_deref(),
            ) {
                self.push_constraint(
                    interner,
                    ConstraintKind::call_at(callsite),
                    &interner.resolve(read.stable_key),
                );
                // The loaded property value is the callee. Keep that flow in
                // the graph explicitly; constraint identities include their
                // kind, so a FieldLoad cannot be joined to a CallConstraint by
                // comparing their complete stable keys.
                self.push_constraint(
                    interner,
                    ConstraintKind::CopyEdge {
                        dst: callsite,
                        src: dst,
                    },
                    &interner.resolve(read.stable_key),
                );
            }
        }

        for binding in &object_model.receiver_bindings {
            if !is_lowerable_object_model_status(&binding.status) {
                continue;
            }
            if let (Some(dst), Some(src)) = (
                context.receiver_destination_node(interner, self, binding),
                context.receiver_source_node(interner, self, binding),
            ) {
                self.push_constraint(
                    interner,
                    ConstraintKind::CopyEdge { dst, src },
                    &interner.resolve(binding.stable_key),
                );
            }
            if let Some(callsite) = context.callsite_node(
                binding
                    .callsite_stable_key
                    .map(|key| interner.resolve(key))
                    .as_deref(),
            ) {
                self.push_constraint(
                    interner,
                    ConstraintKind::call_at(callsite),
                    &interner.resolve(binding.stable_key),
                );
            }
        }

        for link in &object_model.prototype_links {
            if !is_lowerable_object_model_status(&link.status) {
                continue;
            }
            let object_key = interner.resolve(link.object_stable_key);
            let Some(base) = context.object_node(interner, self, &object_key) else {
                continue;
            };
            let prototype_key = interner.resolve(link.prototype_stable_key);
            let Some(src) = context.object_node(interner, self, &prototype_key) else {
                continue;
            };
            self.push_constraint(
                interner,
                ConstraintKind::FieldStore {
                    base,
                    field: link
                        .property_key
                        .as_ref()
                        .map(property_field_label)
                        .unwrap_or_else(|| "$prototype".to_string()),
                    src,
                },
                &interner.resolve(link.stable_key),
            );
        }
    }

    // -- member-of edges ----------------------------------------------------

    fn project_member_of_edges(&mut self, db: &impl AnalysisHost) {
        self.inner.project_member_of_edges(db);
    }

    fn project_value_constraints(&mut self, db: &impl AnalysisHost) {
        self.inner.project_value_constraints(db);
    }

    // -- per-function places ------------------------------------------------

    /// Gives every TS function its `this` and return places, and copies what
    /// each `return` hands back into the return place. The return copy is
    /// `SummaryProjected`: it merges every path of the function and leaves out
    /// returned values that lower to no place, so a call result read through
    /// it is never an exact claim.
    fn project_ts_function_places(
        &mut self,
        db: &impl AnalysisHost,
    ) -> foldhash::HashMap<FunctionId, FunctionPlaces> {
        use crate::analysis_neutral::mir_op::{MirOperationKind, MirValue};
        use crate::analysis_neutral::points_to::facts::PointsToPrecision;
        let interner_handle = db.stable_key_interner();
        let interner = &interner_handle;
        let mut places = foldhash::HashMap::default();
        for function in db.functions() {
            if !function.language.is_ts_family() {
                continue;
            }
            let Some(node) = self.inner.function_node(function.id) else {
                continue;
            };
            let key = interner.resolve(self.inner.node_key_for(node));
            let this = self.inner.intern_node(
                interner,
                NodeKind::FunctionThis(function.id),
                node_key_from_identity("function_this", &key),
            );
            let ret = self.inner.intern_node(
                interner,
                NodeKind::FunctionReturn(function.id),
                node_key_from_identity("function_return", &key),
            );
            places.insert(function.id, FunctionPlaces { node, this, ret });
        }
        if places.is_empty() {
            return places;
        }
        let function_by_body = db
            .mir_bodies()
            .iter()
            .map(|body| (body.id, body.function))
            .collect::<BTreeMap<_, _>>();
        let place_key_by_id = db
            .mir_places()
            .iter()
            .map(|place| (place.id, place.stable_key))
            .collect::<foldhash::HashMap<_, _>>();
        let result_by_site = db
            .call_sites()
            .iter()
            .filter_map(|site| site.result.map(|result| (site.id, result)))
            .collect::<BTreeMap<_, _>>();
        for operation in db.mir_operations() {
            let MirOperationKind::Return { value: Some(value) } = &operation.kind else {
                continue;
            };
            let place = match value {
                MirValue::Place(place) => *place,
                MirValue::CallReturn(site) => match result_by_site.get(site) {
                    Some(result) => *result,
                    None => continue,
                },
                _ => continue,
            };
            let (Some(function), Some(stable)) = (
                function_by_body
                    .get(&operation.body)
                    .and_then(|function| places.get(function)),
                place_key_by_id.get(&place),
            ) else {
                continue;
            };
            let src = self.inner.intern_node(
                interner,
                NodeKind::Place(place),
                place_node_key(&interner.resolve(*stable)),
            );
            self.inner.push_constraint_with_precision(
                interner,
                ConstraintKind::CopyEdge {
                    dst: function.ret,
                    src,
                },
                &interner.resolve(operation.stable_key),
                PointsToPrecision::SummaryProjected,
            );
        }
        places
    }

    fn into_output(self) -> SemanticGraphOutput {
        SemanticGraphOutput {
            library_calls: self.library_calls,
            ..self.inner.into_output()
        }
    }
}

fn direct_binding_emits_copy_edge(kind: TsDirectBindingKind) -> bool {
    matches!(
        kind,
        TsDirectBindingKind::LocalAlias
            | TsDirectBindingKind::ImportedNamed
            | TsDirectBindingKind::ImportedDefault
            | TsDirectBindingKind::ImportedNamespaceMember
            | TsDirectBindingKind::ReExportedAlias
            | TsDirectBindingKind::CommonJsRequireMember
    )
}

struct TsDirectBindingNodeContext<'a> {
    file_by_relative_path: BTreeMap<&'a str, FileId>,
    callsite_node_by_location: BTreeMap<(FileId, u32, u32), SemanticNodeId>,
    function_nodes_by_location: BTreeMap<(FileId, u32, u32), Vec<(String, SemanticNodeId)>>,
}

impl<'a> TsDirectBindingNodeContext<'a> {
    fn new(db: &'a impl AnalysisHost, builder: &GraphBuilder) -> Self {
        let file_by_relative_path = db
            .files()
            .iter()
            .map(|file| (file.relative_path.as_str(), file.id))
            .collect();

        let callsite_node_by_location = db
            .call_sites()
            .iter()
            .filter_map(|site| {
                let node = builder.inner.callsite_node(site.id)?;
                Some(((site.file, site.span.start_byte, site.span.end_byte), node))
            })
            .collect();

        let mut function_nodes_by_location =
            BTreeMap::<(FileId, u32, u32), Vec<(String, SemanticNodeId)>>::new();
        for function in db.functions() {
            let Some(node) = builder.inner.function_node(function.id) else {
                continue;
            };
            function_nodes_by_location
                .entry((
                    function.file,
                    function.span.start_byte,
                    function.span.end_byte,
                ))
                .or_default()
                .push((function.name.clone(), node));
        }
        for nodes in function_nodes_by_location.values_mut() {
            nodes.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        }

        Self {
            file_by_relative_path,
            callsite_node_by_location,
            function_nodes_by_location,
        }
    }

    fn callsite_node_for_binding(&self, callsite_stable_key: &str) -> Option<SemanticNodeId> {
        let identity = TsInventoryStableIdentity::parse(callsite_stable_key)?;
        let file = self.file_by_relative_path.get(identity.file)?;
        self.callsite_node_by_location
            .get(&(*file, identity.start, identity.end))
            .copied()
    }

    fn function_node_for_binding(&self, function_stable_key: &str) -> Option<SemanticNodeId> {
        let identity = TsInventoryStableIdentity::parse(function_stable_key)?;
        let file = self.file_by_relative_path.get(identity.file)?;
        self.function_nodes_by_location
            .get(&(*file, identity.start, identity.end))?
            .iter()
            .find_map(|(name, node)| {
                ts_inventory_display_matches_function_name(identity.display, name).then_some(*node)
            })
    }
}

fn ts_inventory_display_matches_function_name(display: Option<&str>, function_name: &str) -> bool {
    let Some(display) = display else {
        return true;
    };
    function_name == display
        || function_name
            .strip_suffix(display)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

struct TsObjectModelNodeContext<'a> {
    direct: TsDirectBindingNodeContext<'a>,
    object_token_by_key: foldhash::HashMap<Arc<str>, ObjectTokenId>,
    place_by_stable_key: foldhash::HashMap<Arc<str>, PlaceId>,
    synthetic_place_by_key: foldhash::HashMap<String, PlaceId>,
}

impl<'a> TsObjectModelNodeContext<'a> {
    fn new(
        interner: &StableKeyInterner,
        db: &impl AnalysisHost,
        direct: TsDirectBindingNodeContext<'a>,
        object_model: &TsObjectModelOutput,
    ) -> Self {
        let view = interner.read_view();
        let mut unique_allocations = BTreeMap::new();
        for allocation in &object_model.allocations {
            unique_allocations
                .entry(view.text(allocation.stable_key))
                .or_insert(allocation.stable_key);
        }
        let object_token_by_key = unique_allocations
            .into_values()
            .enumerate()
            .map(|(index, stable_key)| (view.arc(stable_key), ObjectTokenId(index as u64)))
            .collect();
        let place_by_stable_key = db
            .mir_places()
            .iter()
            .map(|place| (view.arc(place.stable_key), place.id))
            .collect::<foldhash::HashMap<_, _>>();

        let mut synthetic_place_keys = BTreeSet::new();
        for allocation in &object_model.allocations {
            insert_synthetic_place_key(
                &place_by_stable_key,
                &mut synthetic_place_keys,
                allocation_result_place_identity(view.text(allocation.stable_key)),
            );
        }
        for write in &object_model.property_writes {
            let source_identity = write
                .value_function_stable_key
                .or(write.value_object_stable_key)
                .unwrap_or(write.stable_key);
            insert_synthetic_place_key(
                &place_by_stable_key,
                &mut synthetic_place_keys,
                object_model_place_identity("property_write_source", view.text(source_identity)),
            );
        }
        for read in &object_model.property_reads {
            let key = read
                .destination_stable_key
                .map(|key| view.text(key).to_string())
                .unwrap_or_else(|| {
                    property_read_destination_place_identity(view.text(read.stable_key))
                });
            insert_synthetic_place_key(&place_by_stable_key, &mut synthetic_place_keys, key);
        }
        for binding in &object_model.receiver_bindings {
            let key = binding
                .receiver_place_stable_key
                .map(|key| view.text(key).to_string())
                .unwrap_or_else(|| {
                    receiver_destination_place_identity(view.text(binding.stable_key))
                });
            insert_synthetic_place_key(&place_by_stable_key, &mut synthetic_place_keys, key);
        }
        drop(view);

        let next_place_id = db
            .mir_places()
            .iter()
            .map(|place| place.id.0)
            .max()
            .map_or(0, |max_id| max_id + 1);
        let synthetic_place_by_key = synthetic_place_keys
            .into_iter()
            .enumerate()
            .map(|(index, key)| (key, PlaceId(next_place_id + index as u64)))
            .collect();

        Self {
            direct,
            object_token_by_key,
            place_by_stable_key,
            synthetic_place_by_key,
        }
    }

    fn object_node(
        &self,
        interner: &StableKeyInterner,
        builder: &mut GraphBuilder,
        object_stable_key: &str,
    ) -> Option<SemanticNodeId> {
        let token = *self.object_token_by_key.get(object_stable_key)?;
        Some(builder.intern_node(
            interner,
            NodeKind::AbstractObject(token),
            object_node_key(object_stable_key),
        ))
    }

    fn allocation_place_node(
        &self,
        interner: &StableKeyInterner,
        builder: &mut GraphBuilder,
        allocation_stable_key: &str,
    ) -> Option<SemanticNodeId> {
        self.place_node(
            interner,
            builder,
            &allocation_result_place_identity(allocation_stable_key),
        )
    }

    fn property_write_source_node(
        &self,
        interner: &StableKeyInterner,
        builder: &mut GraphBuilder,
        write: &TsPropertyWriteFact,
    ) -> Option<SemanticNodeId> {
        if let Some(value_object) = write
            .value_object_stable_key
            .map(|key| interner.resolve(key))
            && let Some(node) = self.object_node(interner, builder, &value_object)
        {
            return Some(node);
        }
        if let Some(value_function) = write
            .value_function_stable_key
            .map(|key| interner.resolve(key))
            && let Some(node) = self.direct.function_node_for_binding(&value_function)
        {
            return Some(node);
        }
        self.place_node(
            interner,
            builder,
            &property_write_source_place_identity(interner, write),
        )
    }

    fn property_read_destination_node(
        &self,
        interner: &StableKeyInterner,
        builder: &mut GraphBuilder,
        read: &TsPropertyReadFact,
    ) -> Option<SemanticNodeId> {
        let destination = read
            .destination_stable_key
            .map(|key| interner.resolve(key).to_string())
            .unwrap_or_else(|| {
                property_read_destination_place_identity(&interner.resolve(read.stable_key))
            });
        self.place_node(interner, builder, &destination)
    }

    fn receiver_destination_node(
        &self,
        interner: &StableKeyInterner,
        builder: &mut GraphBuilder,
        binding: &TsReceiverBindingFact,
    ) -> Option<SemanticNodeId> {
        let destination = binding
            .receiver_place_stable_key
            .map(|key| interner.resolve(key).to_string())
            .unwrap_or_else(|| {
                receiver_destination_place_identity(&interner.resolve(binding.stable_key))
            });
        self.place_node(interner, builder, &destination)
    }

    fn receiver_source_node(
        &self,
        interner: &StableKeyInterner,
        builder: &mut GraphBuilder,
        binding: &TsReceiverBindingFact,
    ) -> Option<SemanticNodeId> {
        if let Some(receiver_object) = binding
            .receiver_object_stable_key
            .map(|key| interner.resolve(key))
        {
            return self.object_node(interner, builder, &receiver_object);
        }
        binding
            .receiver_place_stable_key
            .map(|key| interner.resolve(key))
            .and_then(|place| self.place_node(interner, builder, &place))
    }

    fn callsite_node(&self, callsite_stable_key: Option<&str>) -> Option<SemanticNodeId> {
        self.direct.callsite_node_for_binding(callsite_stable_key?)
    }

    fn place_node(
        &self,
        interner: &StableKeyInterner,
        builder: &mut GraphBuilder,
        place_stable_key: &str,
    ) -> Option<SemanticNodeId> {
        if let Some(place) = self.place_by_stable_key.get(place_stable_key) {
            return Some(builder.intern_node(
                interner,
                NodeKind::Place(*place),
                place_node_key(place_stable_key),
            ));
        }
        let place = *self.synthetic_place_by_key.get(place_stable_key)?;
        Some(builder.intern_node(
            interner,
            NodeKind::Place(place),
            place_node_key(place_stable_key),
        ))
    }
}

fn insert_synthetic_place_key(
    place_by_stable_key: &foldhash::HashMap<Arc<str>, PlaceId>,
    synthetic_place_keys: &mut BTreeSet<String>,
    key: String,
) {
    if !place_by_stable_key.contains_key(key.as_str()) {
        synthetic_place_keys.insert(key);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TsInventoryStableIdentity<'a> {
    file: &'a str,
    start: u32,
    end: u32,
    display: Option<&'a str>,
}

impl<'a> TsInventoryStableIdentity<'a> {
    fn parse(stable_key: &'a str) -> Option<Self> {
        let mut cursor = parse_length_prefixed_token(stable_key, 0)?.1;
        let mut file = None;
        let mut start = None;
        let mut end = None;
        let mut display = None;

        while cursor < stable_key.len() {
            if stable_key.as_bytes().get(cursor) != Some(&b'|') {
                return None;
            }
            cursor += 1;
            let (label, next) = parse_length_prefixed_token(stable_key, cursor)?;
            cursor = next;
            if stable_key.as_bytes().get(cursor) != Some(&b'=') {
                return None;
            }
            cursor += 1;
            let (value, next) = parse_length_prefixed_token(stable_key, cursor)?;
            cursor = next;

            match label {
                "file" => file = Some(value),
                "start" => start = value.parse::<u32>().ok(),
                "end" => end = value.parse::<u32>().ok(),
                "display" => display = Some(value),
                _ => {}
            }
        }

        Some(Self {
            file: file?,
            start: start?,
            end: end?,
            display,
        })
    }
}

fn parse_length_prefixed_token(input: &str, start: usize) -> Option<(&str, usize)> {
    let colon = input[start..].find(':')? + start;
    let len = input[start..colon].parse::<usize>().ok()?;
    let value_start = colon + 1;
    let value_end = value_start.checked_add(len)?;
    let value = input.get(value_start..value_end)?;
    Some((value, value_end))
}

// ---------------------------------------------------------------------------
// Stable-key composition helpers composed from referenced identities
// ---------------------------------------------------------------------------

fn object_node_key(object_stable_key: &str) -> String {
    semantic_stable_key(
        FactFamily::AllocationToken,
        &[
            ("node_kind", "abstract_object".to_string()),
            ("identity", object_stable_key.to_string()),
        ],
    )
    .into_string()
}

fn allocation_result_place_identity(allocation_stable_key: &str) -> String {
    object_model_place_identity("allocation_result", allocation_stable_key)
}

fn property_write_source_place_identity(
    interner: &StableKeyInterner,
    write: &TsPropertyWriteFact,
) -> String {
    let source_identity = write
        .value_function_stable_key
        .or(write.value_object_stable_key)
        .unwrap_or(write.stable_key);
    object_model_place_identity("property_write_source", &interner.resolve(source_identity))
}

fn property_read_destination_place_identity(read_stable_key: &str) -> String {
    object_model_place_identity("property_read_destination", read_stable_key)
}

fn receiver_destination_place_identity(receiver_stable_key: &str) -> String {
    object_model_place_identity("receiver_destination", receiver_stable_key)
}

fn object_model_place_identity(kind: &str, identity: &str) -> String {
    semantic_stable_key(
        FactFamily::Place,
        &[
            ("place_kind", kind.to_string()),
            ("identity", identity.to_string()),
        ],
    )
    .into_string()
}

fn property_field_label(property_key: &TsPropertyKey) -> String {
    property_key.field_label()
}

fn is_lowerable_object_model_status(status: &TsObjectModelStatus) -> bool {
    matches!(status, TsObjectModelStatus::Resolved)
}

#[cfg(all(test, feature = "lang-typescript"))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::analysis_api::{
        FunctionFact, ImportFact, ModuleNode, ModuleNodeKind, PackageFact, ResolutionPrecision,
        ResolutionStatus, ResolvedImportFact,
    };
    use crate::analysis_neutral::LocalAnalysisDb;
    use crate::analysis_neutral::adaptation::budget::AdaptationModelBudget;
    use crate::analysis_neutral::adaptation::facts::{
        LoadedModelFact, ModelConfidence, ModelLanguage, RejectionReason,
    };
    use crate::analysis_neutral::adaptation::store::AdaptationModelStore;
    use crate::analysis_neutral::adaptation::validate::ValidationUniverse;
    use crate::analysis_neutral::calls::facts::{
        CallCallee, CallPrecision, CallSiteFact, CallSyntaxKind, CallTargetStatus,
    };
    use crate::analysis_neutral::calls::store::CallOutput;
    use crate::analysis_neutral::ids::{CallSiteId, MirBodyId, MirOpId};
    use crate::analysis_neutral::semantic_graph::store::SemanticGraphStore;
    use crate::internal_core::{
        FileId, FunctionId, ImportId, Language, ModuleNodeId, PackageId, Span,
    };
    use crate::ts::binding::direct::{
        TsDirectBindingModuleFile, TsDirectBindingModuleInput, resolve_direct_bindings,
        resolve_direct_bindings_with_modules,
    };
    use crate::ts::binding::facts::TsDirectBindingReason;
    use crate::ts::inventory::facts::{TsInventoryCallsiteFact, TsInventoryFunctionFact};
    use crate::ts::scope::extract::extract_ts_scope;

    fn span(file: FileId) -> Span {
        Span::new(file, 0, 10, 1, 0, 1, 10)
    }

    fn build_with_object_model(
        db: &impl AnalysisHost,
        object_model: &TsObjectModelOutput,
    ) -> SemanticGraphOutput {
        build_semantic_graph_with_inputs(
            db,
            &[],
            &AdaptationModelStore::default(),
            object_model,
            None,
            no_additional_projection,
            None,
            None,
        )
    }

    /// Builds a tiny in-memory db with one package, one function, and one call site
    /// (the function calling something) — enough to exercise >=1 node, >=1 Call edge,
    /// and >=1 CallConstraint without running the full language pipeline.
    fn fixture_db() -> LocalAnalysisDb {
        let mut db = LocalAnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("main.go"),
            "main.go".to_string(),
            "package main\nfunc main() { run() }\n".to_string(),
        );
        db.push_package(PackageFact::new(
            PackageId::from_raw(0),
            file,
            "main".to_string(),
            span(file),
            Language::Go,
        ));
        let caller = db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            "main".to_string(),
            span(file),
            Language::Go,
            false,
            false,
            1,
            vec!["run".to_string()],
        ));

        let site = CallSiteFact {
            in_throw: false,
            id: CallSiteId(0),
            language: Language::Go,
            file,
            caller,
            owner_symbol: None,
            body: MirBodyId(0),
            operation: MirOpId(0),
            span: span(file),
            kind: CallSyntaxKind::Function,
            callee: CallCallee::Identifier {
                reference: None,
                name: "run".to_string(),
            },
            receiver: None,
            arguments: Vec::new(),
            result: None,
            status: CallTargetStatus::Resolved,
            precision: CallPrecision::SetupAware,
            stable_key: db
                .stable_key_interner()
                .intern("call-site:main:run".to_string()),
        };
        db.replace_call_facts(CallOutput {
            sites: vec![site],
            targets: Vec::new(),
            unresolved: Vec::new(),
        })
        .expect("call replace");

        db
    }

    fn ts_db_with_file(path: &str, source: &str) -> (LocalAnalysisDb, FileId) {
        let mut db = LocalAnalysisDb::new();
        let file = db.add_file(PathBuf::from(path), path.to_string(), source.to_string());
        (db, file)
    }

    fn push_ts_function(
        db: &mut LocalAnalysisDb,
        function: &TsInventoryFunctionFact,
    ) -> FunctionId {
        db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            function.file,
            function
                .display_name
                .clone()
                .unwrap_or_else(|| "<anonymous>".to_string()),
            function.span.clone(),
            Language::TypeScript,
            false,
            false,
            1,
            Vec::new(),
        ))
    }

    fn ts_function<'a>(
        inventory: &'a TsInventoryOutput,
        display_name: &str,
    ) -> &'a TsInventoryFunctionFact {
        inventory
            .functions
            .iter()
            .find(|function| function.display_name.as_deref() == Some(display_name))
            .unwrap_or_else(|| panic!("missing TS function {display_name}"))
    }

    fn ts_callsite<'a>(
        inventory: &'a TsInventoryOutput,
        display_name: &str,
    ) -> &'a TsInventoryCallsiteFact {
        inventory
            .callsites
            .iter()
            .find(|callsite| callsite.display_name.as_deref() == Some(display_name))
            .unwrap_or_else(|| panic!("missing TS callsite {display_name}"))
    }

    fn replace_single_ts_callsite(
        db: &mut LocalAnalysisDb,
        caller: FunctionId,
        callsite: &TsInventoryCallsiteFact,
    ) {
        db.replace_call_facts(CallOutput {
            sites: vec![CallSiteFact {
                in_throw: false,
                id: CallSiteId(0),
                language: Language::TypeScript,
                file: callsite.file,
                caller,
                owner_symbol: None,
                body: MirBodyId(0),
                operation: MirOpId(0),
                span: callsite.span.clone(),
                kind: CallSyntaxKind::Function,
                callee: CallCallee::Identifier {
                    reference: None,
                    name: callsite
                        .display_name
                        .clone()
                        .unwrap_or_else(|| "<dynamic>".to_string()),
                },
                receiver: None,
                arguments: Vec::new(),
                result: None,
                status: CallTargetStatus::Resolved,
                precision: CallPrecision::SetupAware,
                stable_key: db.stable_key_interner().intern(format!(
                    "ts-callsite:{}",
                    db.resolve_stable_key(callsite.stable_key)
                )),
            }],
            targets: Vec::new(),
            unresolved: Vec::new(),
        })
        .expect("call replace");
    }

    #[test]
    fn projected_handles_match_source_nodes_and_skip_excluded_languages() {
        let db = fixture_db();
        let site = &db.call_sites()[0];
        let mut builder = GraphBuilder::default();
        builder.project_nodes(&db);
        let caller = builder.inner.function_node(site.caller).unwrap();
        let call = builder.inner.callsite_node(site.id).unwrap();
        builder.project_call_edges_and_constraints(&db);
        let graph = builder.into_output();
        assert_eq!(
            graph.nodes[caller.0 as usize].kind,
            NodeKind::Function(site.caller)
        );
        assert_eq!(
            graph.nodes[call.0 as usize].kind,
            NodeKind::Callsite(site.id)
        );
        assert!(graph.edges.iter().any(|edge| edge.kind == EdgeKind::Call
            && edge.source == caller
            && edge.target == call));

        let mut excluded = GraphBuilder::default();
        excluded.inner.exclude_language(site.language);
        excluded.project_nodes(&db);
        assert_eq!(excluded.inner.function_node(site.caller), None);
        assert_eq!(excluded.inner.callsite_node(site.id), None);
    }

    #[test]
    fn build_emits_nodes_call_edge_and_call_constraint_with_zero_model_edges() {
        let db = fixture_db();
        let output = build_semantic_graph(&db);

        // At least one node was projected from real facts.
        assert!(!output.nodes.is_empty(), "expected projected nodes");
        // A function node and a callsite node are present.
        assert!(
            output
                .nodes
                .iter()
                .any(|n| matches!(n.kind, NodeKind::Function(_))),
            "expected a function node"
        );
        assert!(
            output
                .nodes
                .iter()
                .any(|n| matches!(n.kind, NodeKind::Callsite(_))),
            "expected a callsite node"
        );

        // >=1 Call edge and >=1 CallConstraint from the call site.
        let call_edges = output
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Call)
            .count();
        assert!(call_edges >= 1, "expected >=1 Call edge, got {call_edges}");

        let call_constraints = output
            .constraints
            .iter()
            .filter(|c| matches!(c.kind, ConstraintKind::CallConstraint { .. }))
            .count();
        assert!(
            call_constraints >= 1,
            "expected >=1 CallConstraint, got {call_constraints}"
        );

        // Exactly zero ModelEdge constraints preserves honest emptiness.
        let model_edges = output
            .constraints
            .iter()
            .filter(|c| matches!(c.kind, ConstraintKind::ModelEdge { .. }))
            .count();
        assert_eq!(model_edges, 0, "ModelEdge must emit zero rows");

        // No precision label is the exact ceiling — graph rows are conservative.
        assert!(
            output
                .nodes
                .iter()
                .all(|n| n.precision == SemanticPrecision::Conservative)
        );

        // The projected graph passes referential validation end-to-end: every edge
        // endpoint and every constraint node reference resolves to a stored node.
        let store = SemanticGraphStore::from_output(output, &db.stable_key_interner())
            .expect("graph validates");
        assert!(!store.nodes().is_empty());
    }

    #[test]
    fn semantic_graph_model_edge_lowers_only_accepted_model_facts() {
        let db = fixture_db();
        let base = build_semantic_graph(&db);
        let source = node_key(&db, &base, |kind| matches!(kind, NodeKind::Callsite(_)));
        let target = node_key(&db, &base, |kind| matches!(kind, NodeKind::Function(_)));
        let store = model_store(
            vec![model_fact(&source, &target)],
            std::slice::from_ref(&source),
            std::slice::from_ref(&target),
        );

        let output =
            build_semantic_graph_with_ts_direct_bindings_and_adaptation_models(&db, &[], &store);
        let model_edges = output
            .constraints
            .iter()
            .filter_map(|constraint| match &constraint.kind {
                ConstraintKind::ModelEdge {
                    source,
                    target,
                    language,
                    scope,
                    confidence,
                    evidence,
                } => Some((*source, *target, language, scope, confidence, evidence)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(model_edges.len(), 1);
        let (_, _, language, scope, confidence, evidence) = model_edges[0];
        assert_eq!(language, "typescript");
        assert_eq!(scope, "src/app.ts");
        assert_eq!(confidence, "heuristic");
        assert_eq!(evidence, &vec!["src/app.ts:10".to_string()]);

        let graph_store = SemanticGraphStore::from_output(output, &db.stable_key_interner())
            .expect("graph validates");
        assert_eq!(
            graph_store
                .constraints()
                .iter()
                .filter(|constraint| matches!(constraint.kind, ConstraintKind::ModelEdge { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn adaptation_model_rejections_do_not_lower_to_model_edges() {
        let db = fixture_db();
        let base = build_semantic_graph(&db);
        let source = node_key(&db, &base, |kind| matches!(kind, NodeKind::Callsite(_)));
        let target = node_key(&db, &base, |kind| matches!(kind, NodeKind::Function(_)));
        let rejected_target = model_store(
            vec![model_fact(&source, "node|function|missing")],
            std::slice::from_ref(&source),
            std::slice::from_ref(&target),
        );
        let rejected_pattern = model_store(
            vec![model_fact(&source, "function::*")],
            std::slice::from_ref(&source),
            std::slice::from_ref(&target),
        );
        let rejected_oracle = model_store(
            vec![model_fact(&source, "expected:benchmark-answer")],
            std::slice::from_ref(&source),
            std::slice::from_ref(&target),
        );

        assert_eq!(
            rejected_target.rejected()[0].reason,
            RejectionReason::NonResolvingTarget
        );
        assert_eq!(
            rejected_pattern.rejected()[0].reason,
            RejectionReason::BroadTargetPattern
        );
        assert_eq!(
            rejected_oracle.rejected()[0].reason,
            RejectionReason::OracleShapedTarget
        );

        for store in [&rejected_target, &rejected_pattern, &rejected_oracle] {
            let output =
                build_semantic_graph_with_ts_direct_bindings_and_adaptation_models(&db, &[], store);
            assert!(
                output
                    .constraints
                    .iter()
                    .all(|constraint| !matches!(constraint.kind, ConstraintKind::ModelEdge { .. }))
            );
        }

        // Control: the same source with the resolving target is accepted.
        let accepted = model_store(vec![model_fact(&source, &target)], &[source], &[target]);
        assert_eq!(accepted.accepted().len(), 1);
    }

    fn node_key(
        db: &impl AnalysisHost,
        output: &SemanticGraphOutput,
        predicate: impl Fn(&NodeKind) -> bool,
    ) -> String {
        db.resolve_stable_key(
            output
                .nodes
                .iter()
                .find(|node| predicate(&node.kind))
                .expect("node exists")
                .stable_key,
        )
        .to_string()
    }

    fn model_store(
        facts: Vec<LoadedModelFact>,
        sources: &[String],
        targets: &[String],
    ) -> AdaptationModelStore {
        let interner = crate::analysis_neutral::LocalAnalysisDb::new().stable_key_interner();
        let universe = ValidationUniverse::new(sources.iter().cloned(), targets.iter().cloned())
            .with_oracle_labels(["expected:benchmark-answer"]);
        AdaptationModelStore::build(
            &interner,
            facts,
            &universe,
            AdaptationModelBudget::default(),
        )
    }

    fn model_fact(source: &str, target: &str) -> LoadedModelFact {
        LoadedModelFact {
            model_path: ".polint/models/framework.toml".to_string(),
            source_pattern: source.to_string(),
            target_pattern: target.to_string(),
            confidence: ModelConfidence::Heuristic,
            language: ModelLanguage::TypeScript,
            scope: "src/app.ts".to_string(),
            evidence: vec!["src/app.ts:10".to_string()],
            stable_key: crate::internal_core::stable_key_for_test(&format!(
                "model:{source}->{target}"
            )),
        }
    }

    #[test]
    fn build_is_read_only_and_deterministic() {
        let db = fixture_db();
        // Building twice over the same db yields byte-identical normalized output —
        // the projection mutates nothing and is order-independent.
        let interner = db.stable_key_interner();
        let a = build_semantic_graph(&db).normalized(&interner);
        let b = build_semantic_graph(&db).normalized(&interner);
        assert_eq!(a.constraints, b.constraints);
        assert_eq!(a.nodes, b.nodes);

        // Building is read-only: the database's call sites and functions remain
        // unchanged.
        let before_sites = db.call_sites().len();
        let before_funcs = db.functions().len();
        let _ = build_semantic_graph(&db);
        assert_eq!(db.call_sites().len(), before_sites);
        assert_eq!(db.functions().len(), before_funcs);
    }

    mod ts_direct_bindings {
        use super::*;

        #[test]
        fn projects_copy_edge_and_call_constraint_for_local_alias() {
            let (mut db, file) = ts_db_with_file(
                "src/app.ts",
                r#"
function f() {}
const alias = f;
function run() {
  alias();
}
"#,
            );
            let interner = db.stable_key_interner();
            let inventory = extract_ts_inventory(&interner, db.file(file).expect("file"));
            let scope = extract_ts_scope(&interner, db.file(file).expect("file"));
            let target = ts_function(&inventory, "f").clone();
            let caller = ts_function(&inventory, "run").clone();
            let callsite = ts_callsite(&inventory, "alias").clone();
            push_ts_function(&mut db, &target);
            let caller = push_ts_function(&mut db, &caller);
            replace_single_ts_callsite(&mut db, caller, &callsite);

            let bindings = resolve_direct_bindings(&interner, &inventory, &scope);
            let output = build_semantic_graph_with_ts_direct_bindings(&db, &bindings.bindings);
            assert_ts_direct_projection(&db, output);
        }

        #[test]
        fn projects_copy_edge_and_call_constraint_for_imported_alias() {
            let mut db = LocalAnalysisDb::new();
            let app_file = db.add_file(
                PathBuf::from("src/app.ts"),
                "src/app.ts".to_string(),
                r#"
import { f as g } from "./m";
function run() {
  g();
}
"#
                .to_string(),
            );
            let module_file = db.add_file(
                PathBuf::from("src/m.ts"),
                "src/m.ts".to_string(),
                "export function f() {}".to_string(),
            );
            let interner = db.stable_key_interner();
            let app_inventory = extract_ts_inventory(&interner, db.file(app_file).expect("app"));
            let app_scope = extract_ts_scope(&interner, db.file(app_file).expect("app"));
            let module_inventory =
                extract_ts_inventory(&interner, db.file(module_file).expect("module"));
            let module_scope = extract_ts_scope(&interner, db.file(module_file).expect("module"));

            let target = ts_function(&module_inventory, "f").clone();
            let caller = ts_function(&app_inventory, "run").clone();
            let callsite = ts_callsite(&app_inventory, "g").clone();
            push_ts_function(&mut db, &target);
            let caller = push_ts_function(&mut db, &caller);
            replace_single_ts_callsite(&mut db, caller, &callsite);
            let import = db.push_import(ImportFact::new(
                ImportId::from_raw(0),
                app_file,
                None,
                "./m".to_string(),
                Span::point(app_file, 1, 0),
                Language::TypeScript,
            ));
            db.replace_module_graph_facts(
                vec![ResolvedImportFact::new(
                    crate::internal_core::ResolvedImportId::from_raw(0),
                    import,
                    app_file,
                    Some(ModuleNodeId::from_raw(1)),
                    ResolutionStatus::Resolved,
                    ResolutionPrecision::ExactFile,
                    None,
                )],
                vec![
                    ModuleNode::new(
                        ModuleNodeId::from_raw(0),
                        ModuleNodeKind::File,
                        "src/app.ts".to_string(),
                        Some(app_file),
                        None,
                        Some(Language::TypeScript),
                    ),
                    ModuleNode::new(
                        ModuleNodeId::from_raw(1),
                        ModuleNodeKind::File,
                        "src/m.ts".to_string(),
                        Some(module_file),
                        None,
                        Some(Language::TypeScript),
                    ),
                ],
                Vec::new(),
            );
            let module_files = vec![TsDirectBindingModuleFile {
                module_node: ModuleNodeId::from_raw(1),
                inventory: &module_inventory,
                scope: &module_scope,
            }];
            let module_input = TsDirectBindingModuleInput {
                imports: db.imports(),
                resolved_imports: db.resolved_imports(),
                module_nodes: db.module_nodes(),
                module_files: &module_files,
            };

            let bindings = resolve_direct_bindings_with_modules(
                &interner,
                &app_inventory,
                &app_scope,
                &module_input,
            );
            let output = build_semantic_graph_with_ts_direct_bindings(&db, &bindings.bindings);
            assert_ts_direct_projection(&db, output);
        }

        #[test]
        fn semantic_graph_only_projection_does_not_add_call_target_facts() {
            let (mut db, file) = ts_db_with_file(
                "src/app.ts",
                r#"
function f() {}
const alias = f;
function run() {
  alias();
}
"#,
            );
            let interner = db.stable_key_interner();
            let inventory = extract_ts_inventory(&interner, db.file(file).expect("file"));
            let scope = extract_ts_scope(&interner, db.file(file).expect("file"));
            let target = ts_function(&inventory, "f").clone();
            let caller = ts_function(&inventory, "run").clone();
            let callsite = ts_callsite(&inventory, "alias").clone();
            push_ts_function(&mut db, &target);
            let caller = push_ts_function(&mut db, &caller);
            replace_single_ts_callsite(&mut db, caller, &callsite);

            let bindings = resolve_direct_bindings(&interner, &inventory, &scope);
            let before_targets = db.call_targets().len();
            let output = build_semantic_graph_with_ts_direct_bindings(&db, &bindings.bindings);

            assert_ts_direct_projection(&db, output);
            assert_eq!(db.call_targets().len(), before_targets);
        }

        #[test]
        fn source_documents_semantic_graph_only_projection() {
            let source = include_str!("semantic_graph_build.rs");

            assert!(source.contains("semantic-graph-only projection"));
            assert!(source.contains("do not create CallTargetFact rows"));
        }

        #[test]
        fn unresolved_no_solver_boundary_rows_emit_zero_target_constraints() {
            let db = LocalAnalysisDb::new();
            let interner = db.stable_key_interner();
            let rows = [
                TsDirectBindingReason::TokenFlowRequired,
                TsDirectBindingReason::PropertyFlowRequired,
                TsDirectBindingReason::PrototypeModelRequired,
                TsDirectBindingReason::ThisModelRequired,
            ]
            .into_iter()
            .map(|reason| unresolved_binding(&interner, reason))
            .collect::<Vec<_>>();

            let output = build_semantic_graph_with_ts_direct_bindings(&db, &rows);

            assert!(output.constraints.iter().all(|constraint| {
                !matches!(constraint.kind, ConstraintKind::CopyEdge { .. })
                    && !matches!(constraint.kind, ConstraintKind::CallConstraint { .. })
            }));
        }

        #[test]
        fn source_has_no_solver_reference_or_token_worklist() {
            let source = include_str!("semantic_graph_build.rs");

            assert!(!source.contains(concat!("analysis", "::solver")));
            assert!(!source.contains(concat!("fixed", "-point")));
            assert!(!source.contains(concat!("token", "-set")));
            assert!(!source.contains(concat!("token", " propagation")));
        }

        fn assert_ts_direct_projection(db: &impl AnalysisHost, output: SemanticGraphOutput) {
            let copy_edges = output
                .constraints
                .iter()
                .filter(|constraint| matches!(constraint.kind, ConstraintKind::CopyEdge { .. }))
                .count();
            let call_constraints = output
                .constraints
                .iter()
                .filter(|constraint| {
                    matches!(constraint.kind, ConstraintKind::CallConstraint { .. })
                })
                .count();

            assert!(copy_edges >= 1, "expected TS direct CopyEdge");
            assert!(call_constraints >= 1, "expected TS direct CallConstraint");
            SemanticGraphStore::from_output(output, &db.stable_key_interner())
                .expect("TS direct graph validates");
        }

        fn unresolved_binding(
            interner: &StableKeyInterner,
            reason: TsDirectBindingReason,
        ) -> TsDirectBindingFact {
            TsDirectBindingFact {
                id: crate::ts::ids::TsDirectBindingId(0),
                callsite: crate::ts::ids::TsInventoryCallsiteId(1),
                callsite_stable_key: interner.intern(format!("callsite:{}", reason.as_str())),
                target_function: None,
                target_function_stable_key: None,
                scope_binding: None,
                scope_binding_stable_key: None,
                resolved_import: None,
                module_node: None,
                kind: TsDirectBindingKind::LocalFunction,
                status: TsDirectBindingStatus::Unresolved,
                reason: Some(reason),
                stable_key: interner.intern(format!("ts_direct_binding:{}", reason.as_str())),
            }
        }
    }

    mod ts_object_model {
        use super::*;
        use crate::ts::object_model::facts::{
            TsObjectAllocationFact, TsObjectAllocationId, TsObjectAllocationKind,
            TsObjectModelStatus, TsPropertyKey, TsPropertyKeyKind, TsPropertyReadFact,
            TsPropertyReadId, TsPropertyWriteFact, TsPropertyWriteId, TsPrototypeLinkFact,
            TsPrototypeLinkId, TsPrototypeLinkKind, TsReceiverBindingFact, TsReceiverBindingId,
            TsReceiverBindingKind,
        };
        use crate::ts::object_model::store::TsObjectModelOutput;

        #[test]
        fn lowers_object_model_rows_to_closed_constraint_vocabulary() {
            let (db, file) = ts_db_with_file("src/app.ts", "const holder = { target: fn };\n");
            let interner = db.stable_key_interner();
            let holder = "object:holder";
            let target_object = "object:target";
            let class_object = "object:class";
            let prototype_object = "object:class:prototype";

            let object_model = TsObjectModelOutput {
                allocations: vec![
                    allocation(
                        &interner,
                        file,
                        holder,
                        TsObjectAllocationKind::ObjectLiteral,
                        10,
                    ),
                    allocation(
                        &interner,
                        file,
                        target_object,
                        TsObjectAllocationKind::FunctionObject,
                        11,
                    ),
                    allocation(
                        &interner,
                        file,
                        class_object,
                        TsObjectAllocationKind::ClassObject,
                        12,
                    ),
                    allocation(
                        &interner,
                        file,
                        prototype_object,
                        TsObjectAllocationKind::PrototypeObject,
                        13,
                    ),
                ],
                property_writes: vec![property_write(&interner, file, holder, target_object)],
                property_reads: vec![computed_property_read(&interner, file, holder)],
                receiver_bindings: vec![receiver_binding(&interner, file, holder)],
                prototype_links: vec![prototype_link(
                    &interner,
                    file,
                    class_object,
                    prototype_object,
                )],
            };

            let output = build_with_object_model(&db, &object_model);

            assert!(
                output
                    .constraints
                    .iter()
                    .any(|constraint| matches!(constraint.kind, ConstraintKind::Alloc { .. })),
                "expected allocation constraint"
            );
            assert!(output.constraints.iter().any(|constraint| {
                matches!(
                    &constraint.kind,
                    ConstraintKind::FieldStore { field, .. } if field == "exact:target"
                )
            }));
            assert!(output.constraints.iter().any(|constraint| {
                matches!(
                    &constraint.kind,
                    ConstraintKind::FieldLoad { field, .. } if field == "computed_bucket"
                )
            }));
            assert!(output.constraints.iter().any(|constraint| {
                matches!(
                    &constraint.kind,
                    ConstraintKind::FieldStore { field, .. } if field == "$prototype"
                )
            }));
            assert!(output.constraints.iter().any(|constraint| {
                matches!(constraint.kind, ConstraintKind::CopyEdge { .. })
                    && db
                        .resolve_stable_key(constraint.stable_key)
                        .contains("receiver")
            }));
            SemanticGraphStore::from_output(output, &db.stable_key_interner())
                .expect("object model graph validates");
        }

        #[test]
        fn object_backed_read_with_real_callsite_emits_call_constraint() {
            let (mut db, file) = ts_db_with_file(
                "src/app.ts",
                r#"
function run() {
  holder.target();
}
"#,
            );
            let interner = db.stable_key_interner();
            let inventory = extract_ts_inventory(&interner, db.file(file).expect("file"));
            let caller = ts_function(&inventory, "run").clone();
            let caller = push_ts_function(&mut db, &caller);
            let callsite = ts_callsite(&inventory, "holder.target").clone();
            replace_single_ts_callsite(&mut db, caller, &callsite);

            let object_model = TsObjectModelOutput {
                allocations: vec![allocation(
                    &interner,
                    file,
                    "object:holder",
                    TsObjectAllocationKind::ObjectLiteral,
                    10,
                )],
                property_writes: Vec::new(),
                property_reads: vec![TsPropertyReadFact {
                    id: TsPropertyReadId(0),
                    file,
                    span: span(file),
                    stable_key: interner.intern("read:holder.target"),
                    base_object_stable_key: interner.intern("object:holder"),
                    property_key: static_property("target"),
                    destination_stable_key: None,
                    callsite: None,
                    callsite_stable_key: Some(callsite.stable_key),
                    status: TsObjectModelStatus::resolved(),
                }],
                receiver_bindings: Vec::new(),
                prototype_links: Vec::new(),
            };

            let output = build_with_object_model(&db, &object_model);

            assert!(output.constraints.iter().any(|constraint| {
                matches!(constraint.kind, ConstraintKind::CallConstraint { .. })
                    && db
                        .resolve_stable_key(constraint.stable_key)
                        .contains("read:holder.target")
            }));
            let loaded = output
                .constraints
                .iter()
                .find_map(|constraint| match constraint.kind {
                    ConstraintKind::FieldLoad { dst, .. } => Some(dst),
                    _ => None,
                })
                .expect("the property value is loaded");
            let callsite = output
                .nodes
                .iter()
                .find_map(|node| matches!(node.kind, NodeKind::Callsite(_)).then_some(node.id))
                .expect("the callsite has a semantic node");
            assert!(
                output.constraints.iter().any(|constraint| {
                    constraint.kind
                        == ConstraintKind::CopyEdge {
                            dst: callsite,
                            src: loaded,
                        }
                }),
                "property values must flow into the callee variable"
            );
            SemanticGraphStore::from_output(output, &db.stable_key_interner())
                .expect("object callsite graph validates");
        }

        fn allocation(
            interner: &StableKeyInterner,
            file: FileId,
            stable_key: &str,
            kind: TsObjectAllocationKind,
            id: u64,
        ) -> TsObjectAllocationFact {
            TsObjectAllocationFact {
                id: TsObjectAllocationId(id),
                file,
                span: span(file),
                stable_key: interner.intern(stable_key),
                lexical_parent_key: Some(interner.intern("scope:module")),
                inventory_function: None,
                inventory_function_stable_key: None,
                inventory_callsite: None,
                inventory_callsite_stable_key: None,
                kind,
                status: TsObjectModelStatus::resolved(),
            }
        }

        fn property_write(
            interner: &StableKeyInterner,
            file: FileId,
            base_object: &str,
            value_object: &str,
        ) -> TsPropertyWriteFact {
            TsPropertyWriteFact {
                id: TsPropertyWriteId(0),
                file,
                span: span(file),
                stable_key: interner.intern("write:holder.target"),
                base_object_stable_key: interner.intern(base_object),
                property_key: static_property("target"),
                value_function: None,
                value_function_stable_key: None,
                value_object_stable_key: Some(interner.intern(value_object)),
                status: TsObjectModelStatus::resolved(),
            }
        }

        fn computed_property_read(
            interner: &StableKeyInterner,
            file: FileId,
            base_object: &str,
        ) -> TsPropertyReadFact {
            TsPropertyReadFact {
                id: TsPropertyReadId(0),
                file,
                span: span(file),
                stable_key: interner.intern("read:holder[computed]"),
                base_object_stable_key: interner.intern(base_object),
                property_key: TsPropertyKey {
                    kind: TsPropertyKeyKind::ComputedBucket,
                    value: None,
                },
                destination_stable_key: None,
                callsite: None,
                callsite_stable_key: None,
                status: TsObjectModelStatus::resolved(),
            }
        }

        fn receiver_binding(
            interner: &StableKeyInterner,
            file: FileId,
            receiver_object: &str,
        ) -> TsReceiverBindingFact {
            TsReceiverBindingFact {
                id: TsReceiverBindingId(0),
                file,
                span: span(file),
                stable_key: interner.intern("receiver:holder.target"),
                kind: TsReceiverBindingKind::MethodCall,
                callsite: None,
                callsite_stable_key: None,
                callee_function: None,
                callee_function_stable_key: None,
                receiver_object_stable_key: Some(interner.intern(receiver_object)),
                receiver_place_stable_key: None,
                lexical_parent_key: Some(interner.intern("scope:module")),
                status: TsObjectModelStatus::resolved(),
            }
        }

        fn prototype_link(
            interner: &StableKeyInterner,
            file: FileId,
            object: &str,
            prototype: &str,
        ) -> TsPrototypeLinkFact {
            TsPrototypeLinkFact {
                id: TsPrototypeLinkId(0),
                file,
                span: span(file),
                stable_key: interner.intern("prototype:class"),
                kind: TsPrototypeLinkKind::ClassPrototype,
                object_stable_key: interner.intern(object),
                prototype_stable_key: interner.intern(prototype),
                property_key: None,
                status: TsObjectModelStatus::resolved(),
            }
        }

        fn static_property(name: &str) -> TsPropertyKey {
            TsPropertyKey {
                kind: TsPropertyKeyKind::Static,
                value: Some(name.to_string()),
            }
        }
    }
}
