//! Projects the lowered value flow of each TS/JS file into the semantic graph.
//!
//! A lowered file's rows become places and constraints of their own, joined to
//! the rest of the graph through the function nodes and their parameter,
//! `this` and return places, and through the call site nodes. Where the rows
//! describe a call site's callee completely, the rows' callee replaces every
//! other source of the site's callee value; everywhere else the rows' call is
//! added beside what earlier projections said, on a call site of its own.
//!
//! The projection never makes the solve more certain than the rows: every
//! variable the rows leave open copies an open place, every value they let
//! escape is passed to an unresolved call, and a call the rows do not describe
//! passes open values to whatever it may call.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};
use serde::{Deserialize, Serialize};

use crate::analysis_api::{ImportSyntax, ResolutionStatus, is_synthetic_ts_js_module_function};
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::adaptation::platform;
use crate::analysis_neutral::ids::SemanticNodeId;
use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::points_to::facts::PointsToPrecision;
use crate::analysis_neutral::semantic_graph::build::node_key_from_identity;
use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
use crate::analysis_neutral::semantic_graph::facts::NodeKind;
use crate::analysis_neutral::semantic_graph::store::LibraryCall;
use crate::internal_core::{FileId, FunctionId, ModuleNodeId, StableKeyId, StableKeyInterner};
use crate::ts::constraints::copies::{Copied, Substitutions, copy_factories, is_copy};
use crate::ts::constraints::described::{
    Capture, Described, ExternalOrigin, FlowReads, Obj, Token, describe_or_copy, describe_program,
    find_factory_reaching,
};
use crate::ts::constraints::{
    CALLEE_ELEMENTS, CONSTRUCTED, DYNAMIC_VALUE, ENUMERATED_VALUE, FlowCall, FlowRow, FlowSpan,
    FlowVar, KEYED_MEMBER, NUMERIC_ELEMENTS, TABLE_MEMBERS, TsValueFlows,
    lower_ts_source_value_flows, private_name,
};

use super::{FunctionPlaces, GraphBuilder, TsFileAnalysis};

/// How one package-local module request resolved inside its own package.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TsRequestResolution {
    /// Resolved to a single file inside the same package (retained even when
    /// that target file could not be lowered so its specifier never triggers a
    /// package model).
    Local(String),
    /// Not a single same-package target; may carry package-local alternative
    /// paths when multiple loader modes split across local files.
    Open { alternatives: Vec<String> },
}

/// Captured pre-projection function span mapping for one file in a package build.
#[derive(Debug, Clone)]
pub(crate) struct TsCapturedFunction {
    pub(crate) span: FlowSpan,
    pub(crate) node: SemanticNodeId,
    pub(crate) this: SemanticNodeId,
    pub(crate) ret: SemanticNodeId,
}

/// Captured pre-projection call site span mapping for one file in a package build.
#[derive(Debug, Clone)]
pub(crate) struct TsCapturedCallsite {
    pub(crate) span: FlowSpan,
    pub(crate) node: SemanticNodeId,
    pub(crate) site_key: String,
}

/// Captured per-file value-flow inputs for package-graph export.
#[derive(Debug, Clone)]
pub(crate) struct TsCapturedFile {
    pub(crate) file_id: FileId,
    pub(crate) path: String,
    pub(crate) flows: TsValueFlows,
    pub(crate) requests: Vec<TsRequestResolution>,
    pub(crate) functions: Vec<TsCapturedFunction>,
    pub(crate) callsites: Vec<TsCapturedCallsite>,
}

/// Opt-in capture of pre-projection TS value-flow inputs and base constraints
/// from a package build, used solely by package-graph export.
#[derive(Debug, Default)]
pub(crate) struct TsValueFlowProjectionCapture {
    /// Pre-sort `SemanticNodeId` -> `StableKeyId` table from `SemanticGraphBuilder`.
    pub(crate) node_keys: Vec<StableKeyId>,
    /// Base constraints (pre-sort node IDs) that survived value-flow projection unchanged.
    pub(crate) surviving_base: Vec<ConstraintFact>,
    /// Base constraints (pre-sort node IDs) mutated or removed by value-flow projection.
    pub(crate) displaced_base: Vec<ConstraintFact>,
    /// Pre-copy per-file value-flow inputs in file order.
    pub(crate) files: Vec<TsCapturedFile>,
}

/// A function node of one file, with the key its signature places derive from.
pub(crate) struct FunctionHandle {
    pub(crate) node: SemanticNodeId,
    pub(crate) this: SemanticNodeId,
    pub(crate) ret: SemanticNodeId,
    pub(crate) key: Arc<str>,
    pub(crate) function_id: Option<FunctionId>,
}

/// A copy of a function made for one call site: the place that holds the
/// copy's object, the function's node, and the identity its signature places
/// derive from.
struct CopyNode {
    node: SemanticNodeId,
    function: SemanticNodeId,
    key: String,
}

/// The graph nodes of one file, by location.
#[derive(Default)]
struct FileNodes {
    functions: BTreeMap<FlowSpan, Vec<FunctionHandle>>,
    callsites: BTreeMap<FlowSpan, Vec<SemanticNodeId>>,
    /// By the span that names the copy.
    copies: BTreeMap<FlowSpan, CopyNode>,
}

impl FileNodes {
    /// The place holding the function value at `span`: the function's node,
    /// or the place of a copy.
    fn value(&self, span: FlowSpan) -> Option<SemanticNodeId> {
        if is_copy(span) {
            self.copies.get(&span).map(|copy| copy.node)
        } else {
            self.function(span).map(|function| function.node)
        }
    }

    /// The function with this span, when exactly one node has it.
    fn function(&self, span: FlowSpan) -> Option<&FunctionHandle> {
        match self.functions.get(&span).map(Vec::as_slice) {
            Some([function]) => Some(function),
            _ => None,
        }
    }

    /// The function with this span, or the one the span is a copy of.
    fn original(&self, span: FlowSpan) -> Option<&FunctionHandle> {
        let Some(copy) = self.copies.get(&span) else {
            return self.function(span);
        };
        let mut functions = self.functions.values().flatten();
        functions.find(|it| it.node == copy.function)
    }

    /// The call site with this span, when exactly one node has it.
    fn callsite(&self, span: FlowSpan) -> Option<SemanticNodeId> {
        match self.callsites.get(&span).map(Vec::as_slice) {
            Some([node]) => Some(*node),
            _ => None,
        }
    }
}

/// Per-file input to the shared TS value-flow projection routine.
pub(crate) struct ValueFlowFileInput<'a> {
    pub(crate) owner: &'a str,
    pub(crate) path: &'a str,
    pub(crate) flows: &'a TsValueFlows,
    /// Same-owner single request target index into the joined file slice
    /// (retained even when that target is unlowered until after description).
    pub(crate) requests: Vec<Option<usize>>,
    /// Foreign targets and split alternatives (already filtered to lowered files).
    pub(crate) links: Vec<Vec<usize>>,
    pub(crate) functions: BTreeMap<FlowSpan, Vec<FunctionHandle>>,
    pub(crate) callsites: BTreeMap<FlowSpan, Vec<SemanticNodeId>>,
    /// All call sites in this file, in deterministic order, for guard constraints.
    pub(crate) all_sites: Vec<(FlowSpan, SemanticNodeId, Arc<str>)>,
}

/// Host adapter supplying base constraints and node interning for the shared
/// TS value-flow projection routine.
pub(crate) trait ValueFlowProjectionHost {
    fn base_constraint_len(&self) -> usize;
    fn base_constraint_kind(&self, at: usize) -> &ConstraintKind;
    fn base_constraint_key(&self, at: usize) -> String;
    /// Whether `apply_projection_changes` needs per-constraint owner labels.
    /// Hosts for a single package DB return `false` to skip tracking owners.
    fn needs_constraint_owners(&self) -> bool {
        false
    }
    /// Whether the run needs the names only the data flow reads.
    fn flow_names(&self) -> bool {
        false
    }
    /// Whether flows follow values through the code of packages.
    fn follows_packages(&self) -> bool {
        false
    }
    /// A call of the file at an index that such a name stands for, with the function
    /// of the program it runs, if it is one that runs a function.
    fn library_call(&mut self, _: usize, _: FlowSpan, _: &str, _: Option<&FunctionHandle>) {}
    fn intern_value_flow_place(&mut self, owner: &str, identity: &str) -> SemanticNodeId;
    fn intern_function_param(
        &mut self,
        owner: &str,
        function: &FunctionHandle,
        position: u8,
    ) -> SemanticNodeId;
    fn intern_function_rest(&mut self, owner: &str, function: &FunctionHandle) -> SemanticNodeId;
    fn apply_projection_changes(
        &mut self,
        added: Vec<(usize, SemanticNodeId, String)>,
        moved: Vec<(usize, SemanticNodeId, String)>,
        named: &HashSet<SemanticNodeId>,
        returns: &HashSet<SemanticNodeId>,
        pending: Vec<(ConstraintKind, String)>,
        pending_owners: Vec<&str>,
    );
}

/// Whether a pre-projection base constraint survives value-flow projection.
pub(crate) fn should_retain_base_constraint(
    kind: &ConstraintKind,
    precision: PointsToPrecision,
    named: &HashSet<SemanticNodeId>,
    returns: &HashSet<SemanticNodeId>,
) -> bool {
    match kind {
        ConstraintKind::CopyEdge { dst, .. } => {
            !(named.contains(dst)
                || (returns.contains(dst) && precision == PointsToPrecision::SummaryProjected))
        }
        ConstraintKind::Alloc { dst, .. } | ConstraintKind::FieldLoad { dst, .. } => {
            !named.contains(dst)
        }
        ConstraintKind::CallConstraint { callsite, .. } => !named.contains(callsite),
        ConstraintKind::FieldStore { .. }
        | ConstraintKind::ModelEdge { .. }
        | ConstraintKind::TypeConstraint { .. }
        | ConstraintKind::Invocation { .. }
        | ConstraintKind::OutsideReadOnly { .. }
        | ConstraintKind::FunctionCopy { .. }
        | ConstraintKind::CopyCall { .. } => true,
    }
}

/// Constraints the projection adds once every file is read, after the ones
/// it replaces are removed.
#[derive(Default)]
struct Pending<'n> {
    constraints: Vec<(ConstraintKind, String)>,
    /// Populated only when the host requests owner labels (stitch replay).
    constraint_owners: Vec<&'n str>,
    /// A lookup's receiver holds one allocation and is never assigned
    /// another value. Share it across reads of the same allocation.
    receivers: HashMap<Token, SemanticNodeId>,
    /// Call sites whose callee the rows name: earlier writes of their callee
    /// value and earlier calls at them are removed.
    named: HashSet<SemanticNodeId>,
    /// Return places of lowered functions: the rows describe every value they
    /// return, so the earlier summary of the returns is removed.
    returns: HashSet<SemanticNodeId>,
    /// Call sites in a factory that copies share; see `FileProjection::call`.
    shared: HashSet<SemanticNodeId>,
    /// The model edges added so far; see `FileProjection::push_model_edge`.
    model_edges: HashSet<ConstraintKind>,
    /// A bind and the hook call can live in different modules. Resolve
    /// these references once both files have projected their places.
    capture_sources: BTreeMap<(usize, FlowVar), SemanticNodeId>,
    capture_reads: Vec<((usize, FlowVar), SemanticNodeId, &'n str, String)>,
}

/// Shared TS value-flow description, factory copying, and projection routine
/// used by both the semantic-graph DB builder and the package-graph stitcher.
pub(crate) fn project_value_flows_shared(
    host: &mut impl ValueFlowProjectionHost,
    inputs: Vec<ValueFlowFileInput<'_>>,
) {
    if inputs.is_empty() {
        return;
    }

    let mut file_owners = Vec::with_capacity(inputs.len());
    let mut file_paths = Vec::with_capacity(inputs.len());
    let mut orig_flows = Vec::with_capacity(inputs.len());
    let mut requests = Vec::with_capacity(inputs.len());
    let mut links = Vec::with_capacity(inputs.len());
    let mut nodes = Vec::with_capacity(inputs.len());
    let mut all_sites = Vec::new();
    for (file_index, input) in inputs.into_iter().enumerate() {
        file_owners.push(input.owner);
        file_paths.push(input.path);
        orig_flows.push(input.flows);
        requests.push(input.requests);
        links.push(input.links);
        nodes.push(FileNodes {
            functions: input.functions,
            callsites: input.callsites,
            copies: BTreeMap::new(),
        });
        for (span, node, site_key) in input.all_sites {
            all_sites.push((file_index, input.owner, span, node, site_key));
        }
    }

    let request_target =
        |file: usize, request: u32| requests[file].get(request as usize).copied().flatten();
    // Factories are copied for each call site the solve finds them called
    // from, and the program is solved again with the copies.
    // A package's graph knows the calls of its own files alone, so only
    // those run copies: the program then answers as the stitch of its
    // packages' graphs.
    //
    // Because `request_target` only links same-package files and factory
    // propagation stops before cross-package outside-instance expansion,
    // multi-package runs can detect same-package factory reaches solely within
    // packages that actually define a factory, avoiding a full-tree first pass.
    let multi_package = file_owners
        .first()
        .is_some_and(|first| file_owners.iter().any(|owner| owner != first));
    let reads = FlowReads {
        names: host.flow_names(),
        links: if multi_package && host.follows_packages() {
            &links
        } else {
            &[]
        },
    };
    let has_factories = orig_flows.iter().any(|flows| !flows.factories.is_empty());
    let (described_alone, copied) = if multi_package && has_factories {
        use rayon::prelude::*;
        let mut by_owner = BTreeMap::<&str, Vec<usize>>::new();
        for (file_index, &owner) in file_owners.iter().enumerate() {
            by_owner.entry(owner).or_default().push(file_index);
        }
        let factory_groups = by_owner
            .into_values()
            .filter(|group| group.iter().any(|&i| !orig_flows[i].factories.is_empty()))
            .collect::<Vec<_>>();
        let group_reaches: Vec<Vec<crate::ts::constraints::copies::Reaching>> = factory_groups
            .par_iter()
            .map(|group| {
                let local_flows: Vec<&TsValueFlows> =
                    group.iter().map(|&global| orig_flows[global]).collect();
                let global_to_local: HashMap<usize, usize> = group
                    .iter()
                    .enumerate()
                    .map(|(local, &global)| (global, local))
                    .collect();
                let mut local_reaching = find_factory_reaching(
                    &local_flows,
                    |local_file, span| nodes[group[local_file]].function(span).is_some(),
                    |local_file, req| {
                        request_target(group[local_file], req)
                            .and_then(|global| global_to_local.get(&global).copied())
                    },
                );
                for reach in &mut local_reaching {
                    reach.file = group[reach.file];
                    reach.factory_file = group[reach.factory_file];
                    for (_, fn_file, _) in &mut reach.callable_args {
                        *fn_file = group[*fn_file as usize] as u32;
                    }
                }
                local_reaching
            })
            .collect();
        let mut reaching = BTreeSet::new();
        for group in group_reaches {
            reaching.extend(group);
        }
        let reaching = reaching.into_iter().collect::<Vec<_>>();
        let copied = copy_factories(&orig_flows, &reaching, &file_owners);
        (None, copied)
    } else {
        match describe_or_copy(
            &orig_flows,
            reads,
            |file, span| nodes[file].function(span).is_some(),
            request_target,
            |mut reaching| {
                reaching.retain(|reach| file_owners[reach.file] == file_owners[reach.factory_file]);
                for reach in &mut reaching {
                    let pkg = file_owners[reach.factory_file];
                    reach
                        .callable_args
                        .retain(|&(_, fn_file, _)| file_owners[fn_file as usize] == pkg);
                }
                let copied = copy_factories(&orig_flows, &reaching, &file_owners);
                copied.any().then_some(copied)
            },
        ) {
            Ok(described) => (Some(described), Copied::none(orig_flows.len())),
            Err(copied) => (None, copied),
        }
    };
    let flows = orig_flows
        .iter()
        .zip(&copied.flows)
        .map(|(&original, copy)| copy.as_ref().unwrap_or(original))
        .collect::<Vec<_>>();
    for (index, &file_flows) in flows.iter().enumerate() {
        for (&copy, original) in &file_flows.copied_functions {
            let Some(function) = nodes[index].function(*original).map(|f| f.node) else {
                continue;
            };
            let key = format!("{}#copy#{}:{}", file_paths[index], copy.0, copy.1);
            let node = host.intern_value_flow_place(file_owners[index], &key);
            nodes[index].copies.insert(
                copy,
                CopyNode {
                    node,
                    function,
                    key,
                },
            );
        }
    }
    let described = described_alone.unwrap_or_else(|| {
        describe_program(
            &flows,
            &copied.substitutions,
            reads,
            |file, span| nodes[file].value(span).is_some(),
            request_target,
        )
    });
    // The graph cannot link a module place from an unlowered file.
    // Project its imports as open values after deciding package identity.
    for request in requests.iter_mut().flatten() {
        if request.is_some_and(|target| !flows[target].lowered) {
            *request = None;
        }
    }
    let base_len = host.base_constraint_len();
    let mut earlier_callees = BTreeSet::new();
    let mut results_by_callsite = BTreeMap::<SemanticNodeId, Vec<SemanticNodeId>>::new();
    for at in 0..base_len {
        if let ConstraintKind::CallConstraint {
            callsite,
            callee,
            result,
            ..
        } = host.base_constraint_kind(at)
        {
            if callee.is_some() {
                earlier_callees.insert(*callsite);
            }
            if let Some(result) = result {
                results_by_callsite
                    .entry(*callsite)
                    .or_default()
                    .push(*result);
            }
        }
    }

    let track_owners = host.needs_constraint_owners();
    let mut pending = Pending::default();
    let mut described_sites = HashSet::<(usize, FlowSpan)>::new();
    let max_params = flows
        .iter()
        .flat_map(|flows| flows.functions.iter().map(|function| function.params))
        .max()
        .unwrap_or(0);
    for (file_index, &file_flows) in flows.iter().enumerate() {
        if !file_flows.lowered {
            continue;
        }
        let mut projection = FileProjection {
            host,
            owner: file_owners[file_index],
            path: file_paths[file_index],
            all_nodes: &nodes,
            file_owners: &file_owners,
            file_paths: &file_paths,
            file_index,
            requests: &requests[file_index],
            links: &links[file_index],
            substitutions: &copied.substitutions[file_index],
            earlier_callees: &earlier_callees,
            places: HashMap::new(),
            pending: &mut pending,
            track_owners,
            rows: 0,
            held_field: None,
            direct_targets: HashSet::new(),
            identity_buf: String::new(),
        };
        projection.project(file_flows, &described[file_index], &results_by_callsite);
        described_sites.extend(file_flows.calls.iter().map(|call| (file_index, call.site)));
    }

    for (input, dst, owner, key) in pending.capture_reads.drain(..) {
        if let Some(&src) = pending.capture_sources.get(&input) {
            pending
                .constraints
                .push((ConstraintKind::CopyEdge { dst, src }, key));
            if track_owners {
                pending.constraint_owners.push(owner);
            }
        }
    }

    // A call the rows do not describe may call a lowered function with
    // anything: it passes open values to every parameter and to `this`.
    for (file_index, owner, span, node, site_key) in all_sites {
        if described_sites.contains(&(file_index, span)) {
            continue;
        }
        let open = host.intern_value_flow_place(owner, "guard#open");
        pending.constraints.push((
            ConstraintKind::CallConstraint {
                callsite: node,
                callee: None,
                receiver: Some(open),
                arguments: vec![open; usize::from(max_params)],
                spread_from: None,
                result: None,
            },
            format!("value_flow_guard:{site_key}"),
        ));
        if track_owners {
            pending.constraint_owners.push(owner);
        }
    }

    let Pending {
        constraints,
        constraint_owners,
        named,
        returns,
        shared,
        ..
    } = pending;
    // At a site copies share, the earlier calls bind at a place of their
    // own as well: it holds what the earlier projections wrote into the
    // site, and the calls name their callees at the site still.
    let mut added = Vec::new();
    let mut moved = Vec::new();
    for at in 0..host.base_constraint_len() {
        match host.base_constraint_kind(at) {
            ConstraintKind::CopyEdge { dst, .. }
            | ConstraintKind::Alloc { dst, .. }
            | ConstraintKind::FieldLoad { dst, .. }
                if shared.contains(dst) && !named.contains(dst) =>
            {
                let dst = *dst;
                let key = host.base_constraint_key(at);
                added.push((at, dst, key));
            }
            ConstraintKind::CallConstraint {
                callsite,
                receiver,
                arguments,
                result,
                ..
            } if shared.contains(callsite)
                && !named.contains(callsite)
                && (receiver.is_some() || !arguments.is_empty() || result.is_some()) =>
            {
                let callsite = *callsite;
                let key = host.base_constraint_key(at);
                moved.push((at, callsite, key));
            }
            _ => {}
        }
    }
    host.apply_projection_changes(
        added,
        moved,
        &named,
        &returns,
        constraints,
        constraint_owners,
    );
}

struct DbProjectionHost<'a> {
    files: Vec<FileId>,
    flow_names: bool,
    follows_packages: bool,
    builder: &'a mut GraphBuilder,
    interner: &'a StableKeyInterner,
    next_place: u64,
    capture: Option<&'a mut TsValueFlowProjectionCapture>,
}

impl ValueFlowProjectionHost for DbProjectionHost<'_> {
    fn flow_names(&self) -> bool {
        self.flow_names
    }

    fn follows_packages(&self) -> bool {
        self.follows_packages
    }

    fn library_call(
        &mut self,
        file: usize,
        span: FlowSpan,
        name: &str,
        run: Option<&FunctionHandle>,
    ) {
        let run = run.map(|function| function.function_id);
        if run == Some(None) {
            return;
        }
        let run = run.flatten();
        self.builder.library_calls.push(LibraryCall {
            file: self.files[file],
            span,
            name: name.to_string(),
            run,
        });
    }

    fn base_constraint_len(&self) -> usize {
        self.builder.inner.constraints().len()
    }

    fn base_constraint_kind(&self, at: usize) -> &ConstraintKind {
        &self.builder.inner.constraints()[at].kind
    }

    fn base_constraint_key(&self, at: usize) -> String {
        let constraint = &self.builder.inner.constraints()[at];
        self.interner.resolve(constraint.stable_key).to_string()
    }

    fn intern_value_flow_place(&mut self, _owner: &str, identity: &str) -> SemanticNodeId {
        self.builder
            .value_flow_place(self.interner, &mut self.next_place, identity)
    }

    fn intern_function_param(
        &mut self,
        _owner: &str,
        function: &FunctionHandle,
        position: u8,
    ) -> SemanticNodeId {
        let function_id = function
            .function_id
            .expect("DB function handle carries FunctionId");
        self.builder.intern_node(
            self.interner,
            NodeKind::FunctionParam(function_id, position),
            node_key_from_identity("function_param", &format!("{}#{position}", function.key)),
        )
    }

    fn intern_function_rest(&mut self, _owner: &str, function: &FunctionHandle) -> SemanticNodeId {
        let function_id = function
            .function_id
            .expect("DB function handle carries FunctionId");
        self.builder.intern_node(
            self.interner,
            NodeKind::FunctionRest(function_id),
            node_key_from_identity("function_rest", &function.key),
        )
    }

    fn apply_projection_changes(
        &mut self,
        added: Vec<(usize, SemanticNodeId, String)>,
        moved: Vec<(usize, SemanticNodeId, String)>,
        named: &HashSet<SemanticNodeId>,
        returns: &HashSet<SemanticNodeId>,
        pending: Vec<(ConstraintKind, String)>,
        _pending_owners: Vec<&str>,
    ) {
        if let Some(capture) = self.capture.as_deref_mut() {
            let moved_indices = moved
                .iter()
                .map(|(at, _, _)| *at)
                .collect::<HashSet<usize>>();
            for (at, constraint) in self.builder.inner.constraints().iter().enumerate() {
                if !moved_indices.contains(&at)
                    && should_retain_base_constraint(
                        &constraint.kind,
                        constraint.precision,
                        named,
                        returns,
                    )
                {
                    capture.surviving_base.push(constraint.clone());
                } else {
                    capture.displaced_base.push(constraint.clone());
                }
            }
        }
        let mut places = BTreeMap::new();
        let mut place_of =
            |builder: &mut GraphBuilder, next_place: &mut u64, site: SemanticNodeId| {
                *places.entry(site).or_insert_with(|| {
                    let key = self
                        .interner
                        .resolve(builder.inner.node_key_for(site))
                        .to_string();
                    builder.value_flow_place(self.interner, next_place, format!("shared#{key}"))
                })
            };
        let mut extra = Vec::with_capacity(added.len() + moved.len());
        for (at, site, key) in added {
            let place = place_of(self.builder, &mut self.next_place, site);
            let mut fact = self.builder.inner.constraints()[at].clone();
            match &mut fact.kind {
                ConstraintKind::CopyEdge { dst, .. }
                | ConstraintKind::Alloc { dst, .. }
                | ConstraintKind::FieldLoad { dst, .. } => *dst = place,
                _ => continue,
            }
            fact.stable_key = self.interner.intern(format!("{key}#shared"));
            extra.push(fact);
        }
        for (at, site, key) in moved {
            let place = place_of(self.builder, &mut self.next_place, site);
            let fact = &mut self.builder.inner.constraints_mut()[at];
            let ConstraintKind::CallConstraint {
                callsite, callee, ..
            } = &mut fact.kind
            else {
                continue;
            };
            *callsite = place;
            if let Some(callee) = *callee {
                extra.push(ConstraintFact {
                    kind: ConstraintKind::CallConstraint {
                        callsite: site,
                        callee: Some(callee),
                        receiver: None,
                        arguments: Vec::new(),
                        spread_from: None,
                        result: None,
                    },
                    stable_key: self.interner.intern(format!("{key}#site")),
                    ..fact.clone()
                });
            }
        }
        self.builder.inner.constraints_mut().extend(extra);
        self.builder.inner.retain_constraints(|constraint| {
            should_retain_base_constraint(&constraint.kind, constraint.precision, named, returns)
        });
        self.builder.inner.push_constraints(self.interner, pending);
    }
}

impl GraphBuilder {
    /// Projects the value flow of every TS/JS file; see the module docs.
    pub(super) fn project_ts_value_flows(
        &mut self,
        db: &impl AnalysisHost,
        ts_analyses: Option<&[TsFileAnalysis]>,
        places: HashMap<FunctionId, FunctionPlaces>,
        mut capture: Option<&mut TsValueFlowProjectionCapture>,
    ) {
        let interner_handle = db.stable_key_interner();
        let interner = &interner_handle;
        let recomputed;
        let flows: Vec<(FileId, &TsValueFlows)> = match ts_analyses {
            Some(analyses) => analyses
                .iter()
                .map(|analysis| (analysis.file, &analysis.value_flows))
                .collect(),
            None => {
                recomputed = db
                    .files()
                    .iter()
                    .filter(|file| file.language.is_ts_family())
                    .map(|file| (file.id, lower_ts_source_value_flows(file)))
                    .collect::<Vec<_>>();
                recomputed
                    .iter()
                    .map(|(file, flows)| (*file, flows))
                    .collect()
            }
        };

        let mut functions_by_file =
            BTreeMap::<FileId, BTreeMap<FlowSpan, Vec<FunctionHandle>>>::new();
        for function in db.functions() {
            // A whole-file declaration shares its span with the synthetic
            // module. Only the declaration is a callable value.
            if !function.language.is_ts_family() || is_synthetic_ts_js_module_function(function) {
                continue;
            }
            let Some(&FunctionPlaces { node, this, ret }) = places.get(&function.id) else {
                continue;
            };
            let key = interner.resolve(self.inner.node_key_for(node));
            functions_by_file
                .entry(function.file)
                .or_default()
                .entry((function.span.start_byte, function.span.end_byte))
                .or_default()
                .push(FunctionHandle {
                    node,
                    this,
                    ret,
                    key,
                    function_id: Some(function.id),
                });
        }
        drop(places);
        let mut callsites_by_file =
            BTreeMap::<FileId, BTreeMap<FlowSpan, Vec<SemanticNodeId>>>::new();
        let mut sites_by_file =
            BTreeMap::<FileId, Vec<(FlowSpan, SemanticNodeId, Arc<str>)>>::new();
        for site in db.call_sites() {
            if !site.language.is_ts_family() {
                continue;
            }
            let Some(node) = self.inner.callsite_node(site.id) else {
                continue;
            };
            let span = (site.span.start_byte, site.span.end_byte);
            callsites_by_file
                .entry(site.file)
                .or_default()
                .entry(span)
                .or_default()
                .push(node);
            sites_by_file.entry(site.file).or_default().push((
                span,
                node,
                interner.resolve(site.stable_key),
            ));
        }
        if flows.is_empty() && functions_by_file.is_empty() && callsites_by_file.is_empty() {
            if let Some(cap) = capture.as_deref_mut() {
                cap.surviving_base
                    .extend(self.inner.constraints().iter().cloned());
            }
            return;
        }

        let file_ids = flows.iter().map(|(file, _)| *file).collect::<Vec<_>>();
        let file_paths = file_ids
            .iter()
            .map(|&file| db.path_for(file))
            .collect::<Vec<_>>();
        let indices = file_ids
            .iter()
            .enumerate()
            .map(|(index, &file)| (file, index))
            .collect::<BTreeMap<_, _>>();
        let module_files = db
            .module_nodes()
            .iter()
            .filter_map(|node| Some((node.id, node.file?)))
            .collect::<BTreeMap<_, _>>();
        // The file each import names, or the files it may load where no one
        // file is its target.
        let resolved = db
            .resolved_imports()
            .iter()
            .map(|import| {
                let target = import
                    .target_node
                    .filter(|_| import.status == ResolutionStatus::Resolved);
                (import.import, (target, &import.alternatives))
            })
            .collect::<BTreeMap<_, _>>();
        let node_file = |node: &ModuleNodeId| {
            module_files
                .get(node)
                .and_then(|file| indices.get(file))
                .copied()
        };
        let mut targets = BTreeMap::<
            (FileId, &str, ImportSyntax),
            BTreeSet<(Option<usize>, BTreeSet<usize>)>,
        >::new();
        for import in db.imports() {
            let (target, alternatives) = resolved
                .get(&import.id)
                .map(|(target, alternatives)| {
                    (
                        target.as_ref().and_then(node_file),
                        alternatives.iter().filter_map(node_file).collect(),
                    )
                })
                .unwrap_or_default();
            targets
                .entry((import.file, &import.path, import.syntax))
                .or_default()
                .insert((target, alternatives));
        }
        // A request into another package is described as outside code, as
        // the package's own graph describes it, and linked beside its open
        // value: the program then answers as the stitch of its packages. A
        // request with no one target is open, and linked beside its open
        // value to every file it may load.
        let packages = file_paths
            .iter()
            .map(|path| install_of(path).0)
            .collect::<Vec<_>>();
        let mut inputs = Vec::with_capacity(flows.len());
        for (index, &(file, file_flows)) in flows.iter().enumerate() {
            let mut file_requests = Vec::with_capacity(file_flows.requests.len());
            let mut file_links = Vec::with_capacity(file_flows.requests.len());
            let mut captured_requests = capture
                .is_some()
                .then(|| Vec::with_capacity(file_flows.requests.len()));
            for request in &file_flows.requests {
                let lowered = |target: &usize| flows[*target].1.lowered;
                let mut candidates = targets
                    .get(&(file, request.specifier.as_ref(), request.syntax))
                    .into_iter()
                    .flatten();
                let (Some((target, alternatives)), None) = (candidates.next(), candidates.next())
                else {
                    file_requests.push(None);
                    file_links.push(Vec::new());
                    if let Some(captured) = captured_requests.as_mut() {
                        captured.push(TsRequestResolution::Open {
                            alternatives: Vec::new(),
                        });
                    }
                    continue;
                };
                // Keep local resolution even when the file could not
                // be lowered. Its name must not select a package model.
                let (req_target, req_links) = match *target {
                    Some(target) if packages[target] != packages[index] => {
                        if let Some(captured) = captured_requests.as_mut() {
                            captured.push(TsRequestResolution::Open {
                                alternatives: Vec::new(),
                            });
                        }
                        (None, Some(target).filter(lowered).into_iter().collect())
                    }
                    Some(target) => {
                        if let Some(captured) = captured_requests.as_mut() {
                            captured.push(TsRequestResolution::Local(file_paths[target].clone()));
                        }
                        (Some(target), Vec::new())
                    }
                    None => {
                        if let Some(captured) = captured_requests.as_mut() {
                            let local_alts = alternatives
                                .iter()
                                .copied()
                                .filter(|&alt| packages[alt] == packages[index])
                                .map(|alt| file_paths[alt].clone())
                                .collect::<Vec<_>>();
                            captured.push(TsRequestResolution::Open {
                                alternatives: local_alts,
                            });
                        }
                        (None, alternatives.iter().copied().filter(lowered).collect())
                    }
                };
                file_requests.push(req_target);
                file_links.push(req_links);
            }
            let file_functions = functions_by_file.remove(&file).unwrap_or_default();
            let file_callsites = callsites_by_file.remove(&file).unwrap_or_default();
            let file_all_sites = sites_by_file.remove(&file).unwrap_or_default();
            if let Some(cap) = capture.as_deref_mut() {
                let cap_functions = file_functions
                    .iter()
                    .flat_map(|(&span, handles)| {
                        handles.iter().map(move |handle| TsCapturedFunction {
                            span,
                            node: handle.node,
                            this: handle.this,
                            ret: handle.ret,
                        })
                    })
                    .collect();
                let cap_callsites = file_all_sites
                    .iter()
                    .map(|&(span, node, ref site_key)| TsCapturedCallsite {
                        span,
                        node,
                        site_key: site_key.to_string(),
                    })
                    .collect();
                cap.files.push(TsCapturedFile {
                    file_id: file,
                    path: file_paths[index].clone(),
                    // Flows are moved from `TsDirectBindingCollection::analyses` once
                    // the selected build finishes; only tests without `ts_analyses` clone.
                    flows: if ts_analyses.is_some() {
                        TsValueFlows::default()
                    } else {
                        file_flows.clone()
                    },
                    requests: captured_requests.unwrap_or_default(),
                    functions: cap_functions,
                    callsites: cap_callsites,
                });
            }
            inputs.push(ValueFlowFileInput {
                owner: packages[index],
                path: file_paths[index].as_str(),
                flows: file_flows,
                requests: file_requests,
                links: file_links,
                functions: file_functions,
                callsites: file_callsites,
                all_sites: file_all_sites,
            });
        }

        let next_place = self.inner.next_place_id();
        let mut host = DbProjectionHost {
            files: file_ids,
            flow_names: db.reads_flow_names(),
            follows_packages: db.follows_packages(),
            builder: self,
            interner,
            next_place,
            capture,
        };
        project_value_flows_shared(&mut host, inputs);
    }

    /// A place of the value flow that stands for no MIR place.
    fn value_flow_place(
        &mut self,
        interner: &StableKeyInterner,
        next_place: &mut u64,
        identity: impl AsRef<str>,
    ) -> SemanticNodeId {
        self.inner
            .intern_value_flow_place(interner, next_place, identity.as_ref())
    }
}

/// The projection of one lowered file.
struct FileProjection<'b, 'n, H: ValueFlowProjectionHost> {
    host: &'b mut H,
    owner: &'n str,
    path: &'n str,
    all_nodes: &'n [FileNodes],
    file_owners: &'n [&'n str],
    file_paths: &'n [&'n str],
    file_index: usize,
    requests: &'n [Option<usize>],
    /// The copies the calls of the file run.
    substitutions: &'n Substitutions,
    /// The files each request is linked to beside its open value: the file
    /// of another package it names, or every file it may load where no one
    /// file is its target.
    links: &'n [Vec<usize>],
    earlier_callees: &'n BTreeSet<SemanticNodeId>,
    places: HashMap<(FlowVar, bool), SemanticNodeId>,
    pending: &'b mut Pending<'n>,
    track_owners: bool,
    rows: usize,
    /// The place [`Self::held_field`] made, once it has.
    held_field: Option<SemanticNodeId>,
    direct_targets: HashSet<(FlowSpan, SemanticNodeId)>,
    identity_buf: String,
}

impl<H: ValueFlowProjectionHost> FileProjection<'_, '_, H> {
    fn nodes(&self) -> &FileNodes {
        &self.all_nodes[self.file_index]
    }

    /// Qualifies private fields with the lexical declaring file's stable
    /// `(owner, path)` identity using length framing so identical class spans
    /// in different files or installations stay disjoint across whole-program
    /// and stitched solves.
    fn projected_field(&self, field: &str) -> String {
        if let Some((accessor, name)) = private_name(field) {
            let (owner, path) = (self.owner, self.path);
            format!(
                "{accessor}private:{}:{owner}:{}:{path}:{name}",
                owner.len(),
                path.len()
            )
        } else if field == NUMERIC_ELEMENTS {
            "$elements".into()
        } else {
            field.to_string()
        }
    }

    fn project(
        &mut self,
        flows: &TsValueFlows,
        described: &Described,
        results_by_callsite: &BTreeMap<SemanticNodeId, Vec<SemanticNodeId>>,
    ) {
        // Prim holds no object, and is written by itself so that the solve
        // does not take it for an unwritten, open place.
        let prim = self.var(FlowVar::Prim, false);
        self.push(ConstraintKind::CopyEdge {
            dst: prim,
            src: prim,
        });
        // The sink is the argument of a call to nothing the graph knows: an
        // unresolved call, whose arguments escape.
        let sink = self.var(FlowVar::Sink, true);
        let sink_call = self.place("sink_call".to_string());
        self.push(ConstraintKind::CallConstraint {
            callsite: sink_call,
            callee: None,
            receiver: None,
            arguments: vec![sink],
            spread_from: None,
            result: None,
        });

        // A parameter no call fills, the `this` of a plain call and a
        // function that falls off its end are `undefined`.
        for function in &flows.functions {
            if is_copy(function.span) {
                self.copy_function(flows, function.span, function.params);
                continue;
            }
            let Some((fn_node, fn_this, fn_ret)) = self
                .nodes()
                .function(function.span)
                .map(|node| (node.node, node.this, node.ret))
            else {
                continue;
            };
            self.push(ConstraintKind::Invocation {
                node: fn_node,
                call: function.invocable.call,
                construct: function.invocable.construct,
            });
            self.pending.returns.insert(fn_ret);
            self.push(ConstraintKind::CopyEdge {
                dst: fn_ret,
                src: prim,
            });
            self.push(ConstraintKind::CopyEdge {
                dst: fn_this,
                src: prim,
            });
            for position in 0..function.params {
                let param = self.var(FlowVar::Param(function.span, position), false);
                self.push(ConstraintKind::CopyEdge {
                    dst: param,
                    src: prim,
                });
            }
            if flows.rests.contains(&function.span) {
                let rest = self.var(FlowVar::Rest(function.span), false);
                self.push(ConstraintKind::CopyEdge {
                    dst: rest,
                    src: prim,
                });
            }
        }

        // A module namespace object is written by its module alone: outside
        // code that holds it reads its fields and can write none.
        let namespace = self.object_place(self.file_index, Obj::Namespace);
        self.push(ConstraintKind::OutsideReadOnly { object: namespace });

        for row in &flows.rows {
            // A callee read through `o[k]` reaches the graph through
            // `element_reads` alone, and a function installed under a key the
            // rows cannot fold is a member the describe solve alone keeps.
            if matches!(row, FlowRow::Load { field, .. } if matches!(field.as_ref(), CALLEE_ELEMENTS | DYNAMIC_VALUE | ENUMERATED_VALUE))
                || matches!(row, FlowRow::Store { field, .. } if field.as_ref() == KEYED_MEMBER)
            {
                continue;
            }
            if let FlowRow::Store { base, field, .. } | FlowRow::Load { base, field, .. } = row
                && field.as_ref() == NUMERIC_ELEMENTS
                && let Some(targets) = described.numeric_targets.get(base)
            {
                for &(target, collection) in targets {
                    let base = self.token_value(target);
                    let field = if collection {
                        NUMERIC_ELEMENTS
                    } else {
                        "$elements"
                    }
                    .into();
                    let kind = match row {
                        FlowRow::Store { src, .. } => ConstraintKind::FieldStore {
                            base,
                            field,
                            src: self.var(*src, false),
                        },
                        FlowRow::Load { dst, .. } => ConstraintKind::FieldLoad {
                            base,
                            field,
                            dst: self.var(*dst, true),
                        },
                        _ => unreachable!(),
                    };
                    self.push(kind);
                }
                continue;
            }
            let kind = match row {
                FlowRow::Copy { dst, src } => ConstraintKind::CopyEdge {
                    dst: self.var(*dst, true),
                    src: self.var(*src, false),
                },
                FlowRow::Alloc { dst, object } => ConstraintKind::Alloc {
                    dst: self.var(*dst, true),
                    object: self.object_place(self.file_index, (*object).into()),
                },
                FlowRow::Load { dst, base, field } if field.as_ref() == CONSTRUCTED => {
                    ConstraintKind::CopyEdge {
                        dst: self.var(*dst, true),
                        src: self.var(*base, false),
                    }
                }
                FlowRow::Load { dst, base, field } => ConstraintKind::FieldLoad {
                    dst: self.var(*dst, true),
                    base: self.var(*base, false),
                    field: self.projected_field(field),
                },
                FlowRow::Store {
                    base, field, src, ..
                } => ConstraintKind::FieldStore {
                    base: self.var(*base, false),
                    field: self.projected_field(field),
                    src: self.var(*src, false),
                },
            };
            self.push(kind);
        }

        for &(token, field, var) in &described.insertions {
            let base = self.token_value(token);
            let src = self.var(var, false);
            self.push(ConstraintKind::FieldStore {
                base,
                field: field.into(),
                src,
            });
        }
        for &span in &described.prototypes {
            let Some(function) = self.nodes().value(span) else {
                continue;
            };
            let prototype =
                self.token_value(Token::Object(self.file_index as u32, Obj::Prototype(span)));
            self.push(ConstraintKind::FieldStore {
                base: function,
                field: "exact:prototype".into(),
                src: prototype,
            });
        }
        self.table_members(flows);
        for &(dst, base) in &described.table_reads {
            let dst = self.var(dst, true);
            let base = self.var(base, false);
            self.push(ConstraintKind::FieldLoad {
                dst,
                base,
                field: TABLE_MEMBERS.into(),
            });
        }
        for &(row, token) in &described.element_reads {
            let FlowRow::Load { dst, .. } = &flows.rows[row] else {
                continue;
            };
            let base = self.token_value(token);
            let dst = self.var(*dst, true);
            self.push(ConstraintKind::FieldLoad {
                dst,
                base,
                field: "$elements".into(),
            });
        }
        for &(row, token) in &described.lookups {
            let FlowRow::Load { dst, field, .. } = &flows.rows[row] else {
                continue;
            };
            let base = self.token_value(token);
            let dst = self.var(*dst, true);
            let field = self.projected_field(field);
            self.push(ConstraintKind::FieldLoad { dst, base, field });
        }

        for &(span, file, var) in &described.receiver_reads {
            let dst = self.var(FlowVar::This(span), true);
            self.capture(file, var, dst);
        }
        for &(span, token) in &described.receiver_token_reads {
            let dst = self.var(FlowVar::This(span), true);
            match token {
                Token::Unknown | Token::Object(_, Obj::Instance(_)) | Token::Outside(..) => {
                    let open = self.var(FlowVar::Open, false);
                    self.push(ConstraintKind::CopyEdge { dst, src: open });
                }
                Token::Object(..) | Token::Function(..) => {
                    let src = self.token_value(token);
                    self.push(ConstraintKind::CopyEdge { dst, src });
                }
                Token::Prim => {}
            }
        }
        for &(values, input) in &described.element_sources {
            let dst = self.var(values, true);
            self.capture_input(input, dst);
        }
        for &var in &described.capture_sources {
            let src = self.var(var, false);
            self.pending
                .capture_sources
                .insert((self.file_index, var), src);
        }
        // Roles belong to the function the user sees, even when each
        // invocation of the factory has a separate function object.
        for &(site, token) in &described.direct_targets {
            if let Token::Function(file, span) = token
                && let Some(target) = self.function_target(file, span)
            {
                self.direct_targets.insert((site, target));
            }
        }

        // The sites a copy calls from: every call there binds its own values
        // to its own callees.
        let shared = flows
            .first_copied_call
            .map(|first| {
                flows.calls[first..]
                    .iter()
                    .map(|call| call.site)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        for (index, call) in flows.calls.iter().enumerate() {
            let copied = flows.first_copied_call.is_some_and(|first| index >= first);
            self.call(
                index,
                call,
                (copied, shared.contains(&call.site)),
                described,
                results_by_callsite,
            );
        }

        let open = self.var(FlowVar::Open, false);
        for var in &described.open {
            if matches!(
                var,
                FlowVar::Open
                    | FlowVar::Outside
                    | FlowVar::Sink
                    | FlowVar::Prim
                    | FlowVar::Function(_)
            ) {
                continue;
            }
            let dst = self.var(*var, true);
            if dst != sink {
                // A variable whose unknown value only outside code writing a
                // field of an object it holds explains is open in that way,
                // and in no other.
                let src = if described.open_by_field.contains(var) {
                    self.held_field()
                } else {
                    open
                };
                self.push(ConstraintKind::CopyEdge { dst, src });
            }
        }
        for span in &described.escaped_functions {
            if let Some(src) = self.nodes().value(*span) {
                self.push(ConstraintKind::CopyEdge { dst: sink, src });
            }
        }
        for object in &described.escaped_objects {
            let src = self.token_value(Token::Object(self.file_index as u32, *object));
            self.push(ConstraintKind::CopyEdge { dst: sink, src });
        }
    }

    /// The own properties and elements the package gives an object by name, in
    /// one slot for a read whose key and receiver are both unknown while
    /// describing, such as one of a table another package exports. Named reads
    /// keep their separate slots.
    fn table_members(&mut self, flows: &TsValueFlows) {
        for (row, flow) in flows.rows.iter().enumerate() {
            // `this.m = f` fills an instance, which is no table.
            let FlowRow::Store {
                base: base @ (FlowVar::Temp(_) | FlowVar::Local(_) | FlowVar::Function(_)),
                field,
                src,
                ..
            } = flow
            else {
                continue;
            };
            let src = if field.starts_with("exact:") {
                self.var(*src, false)
            } else if field.as_ref() == "$array" && *src == FlowVar::Prim {
                let elements = self.place(format!("table#{row}"));
                let base = self.var(*base, false);
                self.push(ConstraintKind::FieldLoad {
                    dst: elements,
                    base,
                    field: "$elements".into(),
                });
                elements
            } else {
                continue;
            };
            let base = self.var(*base, false);
            self.push(ConstraintKind::FieldStore {
                base,
                field: TABLE_MEMBERS.into(),
                src,
            });
        }
    }

    /// Binds a list of unknown length to the functions that reach its call
    /// without a dynamic key. Which function such a key selects says nothing
    /// about the list, so a function read from a table takes no value from it.
    fn unpositioned_call(
        &mut self,
        index: usize,
        functions: &BTreeSet<Token>,
        (arguments, spread_from): (Vec<SemanticNodeId>, Option<usize>),
        result: Option<SemanticNodeId>,
    ) {
        if functions.is_empty() {
            return;
        }
        let callee = self.place(format!("untabled#{index}"));
        for &function in functions {
            let src = self.token_value(function);
            self.push(ConstraintKind::CopyEdge { dst: callee, src });
        }
        let callsite = self.place(format!("untabled_call#{index}"));
        self.push(ConstraintKind::CallConstraint {
            callsite,
            callee: Some(callee),
            receiver: None,
            arguments,
            spread_from,
            result,
        });
    }

    fn call(
        &mut self,
        index: usize,
        call: &FlowCall,
        (in_copy, shared): (bool, bool),
        described: &Described,
        results_by_callsite: &BTreeMap<SemanticNodeId, Vec<SemanticNodeId>>,
    ) {
        if let Some(source) = self.nodes().callsite(call.site) {
            for (token, paths) in described.bound_targets.get(&index).into_iter().flatten() {
                if paths.bound
                    && let Token::Function(file, span) = token
                    && let Some(target) = self.function_target(*file, *span)
                {
                    let role = if paths.direct || self.direct_targets.contains(&(call.site, target))
                    {
                        "ambiguous:bound"
                    } else {
                        "invocation:bound"
                    };
                    self.push_model_edge(source, target, role);
                }
            }
            for (label, run) in described.library.get(&index).into_iter().flatten() {
                let run = run.map(|token| match token {
                    Token::Function(file, span) => self.all_nodes[file as usize].original(span),
                    _ => None,
                });
                if !matches!(run, Some(None)) {
                    let (file, run) = (self.file_index, run.flatten());
                    self.host.library_call(file, call.site, label, run);
                }
            }
            for ((label, origin), paths) in described.external.get(&index).into_iter().flatten() {
                let target = self.place(format!("external#{label}"));
                let kind = match origin {
                    ExternalOrigin::Import if call.model.is_some() => "callback:import",
                    ExternalOrigin::Import => "import",
                    ExternalOrigin::Callback => "callback:external",
                    ExternalOrigin::Invocation => "invocation:external",
                    ExternalOrigin::Model if call.model.is_some() => "callback:external",
                    ExternalOrigin::Model => "external",
                };
                let remapped = if !paths.bound || kind.starts_with("callback:") {
                    ""
                } else if paths.direct {
                    "ambiguous:"
                } else {
                    "invocation:"
                };
                self.push_model_edge(source, target, &format!("{remapped}{kind}:{label}"));
            }
            for (label, token) in described.callbacks.get(&index).into_iter().flatten() {
                if let Token::Function(file, span) = token
                    && let Some(target) = self.function_target(*file, *span)
                {
                    self.push_model_edge(source, target, &format!("callback:{label}"));
                }
            }
        }
        if let Some(captured) = described.captured_identities.get(&index) {
            let dst = self.var(call.result, true);
            for &input in captured {
                self.capture_input(input, dst);
            }
        }
        if described.identities.contains(&index) {
            let dst = self.var(call.result, true);
            for &argument in call.first_argument_candidates() {
                let src = self.var(argument, false);
                self.push(ConstraintKind::CopyEdge { dst, src });
            }
        }
        if let Some(model) = &call.model {
            let jsx = crate::ts::constraints::platform::embedded()
                .and_then(|p| p.app.as_ref())
                .is_some_and(|app| {
                    app.jsx_component == model.as_ref() || app.jsx_event == model.as_ref()
                });
            if let Some(source) = self.nodes().callsite(call.site) {
                for token in described.model_targets.get(&index).into_iter().flatten() {
                    if let Token::Function(file, span) = token
                        && let Some(target) = self.function_target(*file, *span)
                    {
                        if jsx {
                            self.push_model_edge(source, target, &format!("callback:{model}"));
                        } else if model.starts_with("callback:") {
                            self.push_model_edge(source, target, model);
                        } else {
                            // Even synchronous invocations (including call,
                            // apply and bound functions) have their own argument
                            // list. Keep that distinction on the source edge.
                            let role = if self.direct_targets.contains(&(call.site, target)) {
                                "ambiguous"
                            } else {
                                "invocation"
                            };
                            self.push_model_edge(source, target, &format!("{role}:{model}"));
                        }
                    }
                }
            }
            if jsx {
                // JSX passes the component and props to the runtime. Neither
                // the callback's arguments nor its return are visible here.
                return;
            }
            // Argument and return flow uses an internal call site. Only the
            // validated model edge reaches the source call site's targets.
            let callsite = self.place(format!("platform#{}:{}#{index}", call.site.0, call.site.1));
            let callee = self.var(call.callee, false);
            let receiver = self.call_receiver(index, call, described);
            let (mut arguments, mut spread_from) = self.call_arguments(index, call, described);
            let mut result = Some(self.var(call.result, true));
            if let Some(functions) = described.table_calls.get(&index) {
                let list = (std::mem::take(&mut arguments), spread_from.take());
                self.unpositioned_call(index, functions, list, result.take());
            }
            self.push(ConstraintKind::CallConstraint {
                callsite,
                callee: Some(callee),
                receiver,
                arguments,
                spread_from,
                result,
            });
            return;
        }
        if let Some((base, getters)) = described.accessor_reads.get(&index) {
            self.accessor_call(index, call, *base, getters);
        }
        let callee = self.var(call.callee, false);
        let receiver = self.call_receiver(index, call, described);
        let (mut arguments, spread_from) = self.call_arguments(index, call, described);
        let result = self.var(call.result, true);
        let named = described.named.get(&call.site).copied();
        if named.is_none() {
            // A non-callable object can occur beside a function without an
            // unknown token. That alternative still prevents a complete answer.
            let open = self.var(FlowVar::Open, false);
            // The open source must stay unwritten, and Prim must stay closed.
            if callee != open && call.callee != FlowVar::Prim {
                let src = if described.callee_open_by_field.contains(&index) {
                    self.held_field()
                } else {
                    open
                };
                self.push(ConstraintKind::CopyEdge { dst: callee, src });
            }
        }
        let real_site = self.nodes().callsite(call.site);
        if let Some(real_site) = real_site {
            self.push(ConstraintKind::Invocation {
                node: real_site,
                call: !call.construct,
                construct: call.construct,
            });
        }
        let site = real_site.filter(|site| named.is_some() || !self.earlier_callees.contains(site));
        if named.is_some()
            && let Some(tokens) = described.open_named.get(&index)
            && !tokens.is_empty()
            && !matches!(
                call.callee,
                FlowVar::Open | FlowVar::Outside | FlowVar::Prim
            )
        {
            let open = self.var(FlowVar::Open, false);
            if callee != open {
                // The functions the rows find at a call they leave open, read
                // from a receiver outside code may have constructed, are callee
                // values of the call. The instance they are read from is not a
                // value of the graph: outside code holds it.
                for token in tokens {
                    if let Token::Function(file, span) = token
                        && let Some(src) = self.function_value(*file, *span)
                    {
                        self.push(ConstraintKind::CopyEdge { dst: callee, src });
                    }
                }
            }
        }
        if let (Some(params), None) = (named, spread_from) {
            // A parameter the call leaves out is `undefined`.
            let prim = self.var(FlowVar::Prim, false);
            arguments.resize(arguments.len().max(usize::from(params)), prim);
        }
        if shared && let Some(real_site) = real_site {
            self.pending.shared.insert(real_site);
        }
        let callsite = match site {
            Some(site) => {
                if named.is_some() {
                    self.pending.named.insert(site);
                }
                for &earlier in results_by_callsite.get(&site).into_iter().flatten() {
                    self.push(ConstraintKind::CopyEdge {
                        dst: earlier,
                        src: result,
                    });
                }
                if shared {
                    // The site's callees are those of every copy of the
                    // function around it, and of the function itself. Each
                    // call names its callees there, and binds its own values
                    // to its own callees at a place of its own.
                    self.push(ConstraintKind::CallConstraint {
                        callsite: site,
                        callee: Some(callee),
                        receiver: None,
                        arguments: Vec::new(),
                        spread_from: None,
                        result: None,
                    });
                    self.place(format!("call#{}:{}#{index}", call.site.0, call.site.1))
                } else {
                    site
                }
            }
            None => {
                // Where the earlier answer stays at the site, the function's
                // own body reads the result through the earlier constraints
                // of the site. A copy has no such constraints: its call reads
                // the site's earlier results itself.
                if let Some(real_site) = real_site
                    && in_copy
                {
                    for &earlier in results_by_callsite.get(&real_site).into_iter().flatten() {
                        self.push(ConstraintKind::CopyEdge {
                            dst: result,
                            src: earlier,
                        });
                    }
                }
                self.place(format!("call#{}:{}#{index}", call.site.0, call.site.1))
            }
        };
        let mut spread_from = spread_from;
        let mut result = Some(result);
        if let Some(functions) = described.table_calls.get(&index) {
            let list = (std::mem::take(&mut arguments), spread_from.take());
            self.unpositioned_call(index, functions, list, result.take());
        }
        self.push(ConstraintKind::CallConstraint {
            callsite,
            callee: Some(callee),
            receiver,
            arguments,
            spread_from,
            result,
        });
        for substitution in self.substitutions.get(&call.site).into_iter().flatten() {
            let file_nodes = &self.all_nodes[substitution.file as usize];
            if let (Some(function), Some(copy)) = (
                file_nodes.function(substitution.function),
                file_nodes.copies.get(&substitution.copy),
            ) {
                self.push(ConstraintKind::CopyCall {
                    callsite,
                    function: function.node,
                    copy: copy.node,
                });
            }
        }
    }

    fn capture_input(&mut self, input: Capture, dst: SemanticNodeId) {
        match input {
            Capture::Variable(file, var) => self.capture(file, var, dst),
            Capture::Field(token, field) => {
                let base = self.token_value(token);
                self.push(ConstraintKind::FieldLoad {
                    dst,
                    base,
                    field: field.into(),
                });
            }
        }
    }

    fn capture(&mut self, file: usize, var: FlowVar, dst: SemanticNodeId) {
        if file == self.file_index || file == usize::MAX {
            let src = self.var(var, false);
            self.push(ConstraintKind::CopyEdge { dst, src });
        } else {
            let key = self.next_row_key();
            self.pending
                .capture_reads
                .push(((file, var), dst, self.owner, key));
        }
    }

    fn call_receiver(
        &mut self,
        index: usize,
        call: &FlowCall,
        described: &Described,
    ) -> Option<SemanticNodeId> {
        if described.paired_member_calls.contains(&index)
            || described
                .bound_inputs
                .get(&index)
                .is_some_and(|inputs| !inputs.receivers.is_empty())
        {
            // The individual signature copies supply the values. Keep a
            // receiver dependency so a weak callee still weakens its this.
            return Some(self.var(FlowVar::Prim, false));
        }
        call.receiver.map(|var| self.var(var, false))
    }

    /// Both ordinary and modeled invocations can call a bound function.
    fn call_arguments(
        &mut self,
        index: usize,
        call: &FlowCall,
        described: &Described,
    ) -> (Vec<SemanticNodeId>, Option<usize>) {
        if let Some(inputs) = described.bound_inputs.get(&index) {
            let mut arguments = Vec::new();
            for (position, sources) in inputs.positions.iter().enumerate() {
                let dst = self.place(format!("bound#{index}#{position}"));
                for &(file, var) in sources {
                    self.capture(file, var, dst);
                }
                arguments.push(dst);
            }
            (arguments, inputs.spread_from)
        } else {
            (
                call.arguments
                    .iter()
                    .map(|argument| self.var(*argument, false))
                    .collect::<Vec<_>>(),
                call.spread_from,
            )
        }
    }

    /// The place holding the function value of `file` at `span`.
    fn function_value(&self, file: u32, span: FlowSpan) -> Option<SemanticNodeId> {
        self.all_nodes[file as usize].value(span)
    }

    /// The function a call of the value of `file` at `span` runs: the
    /// function itself, or the one a copy was made of.
    fn function_target(&self, file: u32, span: FlowSpan) -> Option<SemanticNodeId> {
        let nodes = &self.all_nodes[file as usize];
        if is_copy(span) {
            nodes.copies.get(&span).map(|copy| copy.function)
        } else {
            nodes.function(span).map(|function| function.node)
        }
    }

    /// The constraints of a copy of a function: the copy is a callable
    /// object of the function with places of its own, and, as for any
    /// function, a parameter no call fills, the `this` of a plain call and
    /// a function that falls off its end are `undefined`.
    fn copy_function(&mut self, flows: &TsValueFlows, span: FlowSpan, params: u8) {
        let Some(copy) = self.nodes().copies.get(&span) else {
            return;
        };
        let (node, function) = (copy.node, copy.function);
        let prim = self.var(FlowVar::Prim, false);
        let params = (0..params)
            .map(|position| self.var(FlowVar::Param(span, position), true))
            .collect::<Vec<_>>();
        let rest = flows
            .rests
            .contains(&span)
            .then(|| self.var(FlowVar::Rest(span), true));
        let this = self.var(FlowVar::This(span), true);
        let ret = self.var(FlowVar::Return(span), true);
        for &dst in params.iter().chain(&rest).chain([&this, &ret]) {
            self.push(ConstraintKind::CopyEdge { dst, src: prim });
        }
        self.push(ConstraintKind::FunctionCopy {
            copy: node,
            function,
            params,
            rest,
            this,
            ret,
        });
    }

    /// A parameter, `this`, rest or return place of a copy.
    fn copy_signature(&mut self, span: FlowSpan, kind: &str) -> Option<SemanticNodeId> {
        let key = self.nodes().copies.get(&span)?.key.clone();
        Some(
            self.host
                .intern_value_flow_place(self.owner, &format!("{key}#{kind}")),
        )
    }

    /// The place that is open in one way: it reads a field of an object
    /// code outside holds, which that code may have written. The object is
    /// one of this file's own, passed to the unresolved call that takes what
    /// escapes, and nothing stores the field, so the place holds no value.
    fn held_field(&mut self) -> SemanticNodeId {
        if let Some(place) = self.held_field {
            return place;
        }
        let holder = self.place("held#holder".to_string());
        let object = self
            .host
            .intern_value_flow_place(self.owner, &format!("{}#object#held", self.path));
        self.push(ConstraintKind::Alloc {
            dst: holder,
            object,
        });
        let sink = self.var(FlowVar::Sink, true);
        self.push(ConstraintKind::CopyEdge {
            dst: sink,
            src: holder,
        });
        let place = self.place("held#field".to_string());
        self.push(ConstraintKind::FieldLoad {
            dst: place,
            base: holder,
            field: "$held".into(),
        });
        self.held_field = Some(place);
        place
    }

    /// The node of a variable. A variable of a function the graph has no node
    /// for is open where it is read, and escapes where it is written.
    fn var(&mut self, var: FlowVar, written: bool) -> SemanticNodeId {
        // Only a missing function or signature distinguishes a read (open)
        // from a write (sink). Intern locals and temporaries once for both.
        let written = written
            && matches!(
                var,
                FlowVar::Function(_)
                    | FlowVar::Param(..)
                    | FlowVar::This(_)
                    | FlowVar::Return(_)
                    | FlowVar::Rest(_)
            );
        if let Some(node) = self.places.get(&(var, written)) {
            return *node;
        }
        let missing = if written {
            FlowVar::Sink
        } else {
            FlowVar::Open
        };
        let node = match var {
            FlowVar::Namespace => self.place("namespace".into()),
            FlowVar::Module => self.place("module".into()),
            FlowVar::Exports => self.place("exports".into()),
            FlowVar::RequestNamespace(request) | FlowVar::RequestModule(request) => {
                let namespace = matches!(var, FlowVar::RequestNamespace(_));
                let dst = self.place(format!(
                    "request#{}#{request}",
                    if namespace { "namespace" } else { "module" }
                ));
                let module_place = |this: &mut Self, target: usize| {
                    this.host.intern_value_flow_place(
                        this.file_owners[target],
                        &format!(
                            "{}#{}",
                            this.file_paths[target],
                            if namespace { "namespace" } else { "module" }
                        ),
                    )
                };
                let src = match self.requests.get(request as usize).copied().flatten() {
                    Some(target) => module_place(self, target),
                    None => self.var(FlowVar::Open, false),
                };
                self.push(ConstraintKind::CopyEdge { dst, src });
                for &target in self.links.get(request as usize).into_iter().flatten() {
                    let src = module_place(self, target);
                    self.push(ConstraintKind::CopyEdge { dst, src });
                }
                dst
            }
            FlowVar::Local(symbol) => self.place_fmt(format_args!("local#{symbol}")),
            FlowVar::Temp(temp) => self.place_fmt(format_args!("temp#{temp}")),
            FlowVar::Open => self.place_str("open"),
            FlowVar::Outside => self.var(FlowVar::Open, false),
            FlowVar::Sink => self.place_str("sink"),
            FlowVar::Prim => self.place_str("prim"),
            FlowVar::Function(span) if is_copy(span) => match self.nodes().value(span) {
                Some(node) => node,
                None => self.var(missing, written),
            },
            FlowVar::Param(span, position) if is_copy(span) => {
                match self.copy_signature(span, &format!("param#{position}")) {
                    Some(node) => node,
                    None => self.var(missing, written),
                }
            }
            FlowVar::This(span) | FlowVar::Return(span) | FlowVar::Rest(span) if is_copy(span) => {
                let kind = match var {
                    FlowVar::This(_) => "this",
                    FlowVar::Return(_) => "return",
                    _ => "rest",
                };
                match self.copy_signature(span, kind) {
                    Some(node) => node,
                    None => self.var(missing, written),
                }
            }
            FlowVar::Function(span) => match self.nodes().function(span) {
                Some(function) => function.node,
                None => self.var(missing, written),
            },
            FlowVar::Param(span, position) => {
                match self.all_nodes[self.file_index].function(span) {
                    Some(function) => self
                        .host
                        .intern_function_param(self.owner, function, position),
                    None => self.var(missing, written),
                }
            }
            FlowVar::This(span) => match self.nodes().function(span) {
                Some(function) => function.this,
                None => self.var(missing, written),
            },
            FlowVar::Return(span) => match self.nodes().function(span) {
                Some(function) => function.ret,
                None => self.var(missing, written),
            },
            FlowVar::Rest(span) => match self.all_nodes[self.file_index].function(span) {
                Some(function) => self.host.intern_function_rest(self.owner, function),
                None => self.var(missing, written),
            },
        };
        self.places.insert((var, written), node);
        node
    }

    fn object_place(&mut self, file: usize, object: Obj) -> SemanticNodeId {
        self.identity_buf.clear();
        self.identity_buf.push_str(self.file_paths[file]);
        self.identity_buf.push_str("#object#");
        match object {
            Obj::Site(span) => {
                let _ = write!(&mut self.identity_buf, "{}:{}", span.0, span.1);
            }
            Obj::Prototype(span) => {
                let _ = write!(&mut self.identity_buf, "prototype#{}:{}", span.0, span.1);
            }
            Obj::Instance((start, end)) => {
                let _ = write!(&mut self.identity_buf, "instance#{start}:{end}");
            }
            Obj::Namespace => self.identity_buf.push_str("namespace"),
            Obj::Module => self.identity_buf.push_str("module"),
            Obj::Exports => self.identity_buf.push_str("exports"),
        }
        self.host
            .intern_value_flow_place(self.file_owners[file], &self.identity_buf)
    }

    fn token_value(&mut self, token: Token) -> SemanticNodeId {
        if let Some(&receiver) = self.pending.receivers.get(&token) {
            // Reserve the original row so later identities stay stable.
            self.rows += 1;
            return receiver;
        }
        let rows = self.rows;
        let tmp = self.place_fmt(format_args!("lookup#{rows}"));
        match token {
            Token::Object(file, object) => {
                let object = self.object_place(file as usize, object);
                self.push(ConstraintKind::Alloc { dst: tmp, object });
                self.pending.receivers.insert(token, tmp);
            }
            Token::Function(file, span) => {
                let src = self.function_value(file, span);
                let src = src.unwrap_or_else(|| self.var(FlowVar::Open, false));
                self.push(ConstraintKind::CopyEdge { dst: tmp, src });
            }
            // An object as outside code holds it is no value of the graph.
            Token::Unknown | Token::Prim | Token::Outside(..) => {}
        }
        tmp
    }

    /// The getters the read of a call's callee runs: each is a target of the
    /// call, as a model edge, and runs with the object read from as `this`
    /// at an internal call site, its return being the value read.
    fn accessor_call(
        &mut self,
        index: usize,
        call: &FlowCall,
        base: FlowVar,
        getters: &BTreeSet<Token>,
    ) {
        let source = self.nodes().callsite(call.site);
        let callee = self.place(format!(
            "accessor-callee#{}:{}#{index}",
            call.site.0, call.site.1
        ));
        for token in getters {
            let Token::Function(file, span) = token else {
                continue;
            };
            let (Some(value), Some(target)) = (
                self.function_value(*file, *span),
                self.function_target(*file, *span),
            ) else {
                continue;
            };
            self.push(ConstraintKind::CopyEdge {
                dst: callee,
                src: value,
            });
            if let Some(source) = source {
                self.push_model_edge(source, target, "accessor");
            }
        }
        let callsite = self.place(format!("accessor#{}:{}#{index}", call.site.0, call.site.1));
        let receiver = self.var(base, false);
        let result = self.var(call.callee, true);
        self.push(ConstraintKind::CallConstraint {
            callsite,
            callee: Some(callee),
            receiver: Some(receiver),
            arguments: Vec::new(),
            spread_from: None,
            result: Some(result),
        });
    }

    fn place(&mut self, local: String) -> SemanticNodeId {
        self.place_str(&local)
    }

    fn place_str(&mut self, local: &str) -> SemanticNodeId {
        self.identity_buf.clear();
        self.identity_buf.push_str(self.path);
        self.identity_buf.push('#');
        self.identity_buf.push_str(local);
        self.host
            .intern_value_flow_place(self.owner, &self.identity_buf)
    }

    fn place_fmt(&mut self, args: std::fmt::Arguments<'_>) -> SemanticNodeId {
        self.identity_buf.clear();
        self.identity_buf.push_str(self.path);
        self.identity_buf.push('#');
        let _ = self.identity_buf.write_fmt(args);
        self.host
            .intern_value_flow_place(self.owner, &self.identity_buf)
    }

    /// Adds the conservative edge the platform model `model` gives from the
    /// call site `source` to `target`, once. The copies of a function are that
    /// function, so a model that finds the function and its copies at one site
    /// gives one edge. The row keeps its number either way, so a merged edge
    /// leaves the identities of the rows after it as they are.
    fn push_model_edge(&mut self, source: SemanticNodeId, target: SemanticNodeId, model: &str) {
        let kind = ConstraintKind::ModelEdge {
            source,
            target,
            language: "javascript".into(),
            scope: self.path.to_string(),
            confidence: "conservative".into(),
            evidence: vec![
                format!("{}{model}", platform::EVIDENCE_PREFIX),
                platform::digest_evidence(),
            ],
        };
        if self.pending.model_edges.insert(kind.clone()) {
            self.push(kind);
        } else {
            self.rows += 1;
        }
    }

    fn next_row_key(&mut self) -> String {
        let identity = format!("value_flow:{}#row#{}", self.path, self.rows);
        self.rows += 1;
        identity
    }

    fn push(&mut self, kind: ConstraintKind) {
        let identity = self.next_row_key();
        self.pending.constraints.push((kind, identity));
        if self.track_owners {
            self.pending.constraint_owners.push(self.owner);
        }
    }
}
