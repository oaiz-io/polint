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

use crate::analysis_api::{
    FunctionFact, ImportSyntax, ResolutionStatus, is_synthetic_ts_js_module_function,
};
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::adaptation::platform;
use crate::analysis_neutral::ids::SemanticNodeId;
use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::points_to::facts::PointsToPrecision;
use crate::analysis_neutral::semantic_graph::build::node_key_from_identity;
use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
use crate::analysis_neutral::semantic_graph::facts::NodeKind;
use crate::internal_core::{FileId, FunctionId, ModuleNodeId, StableKeyInterner};
use crate::ts::constraints::copies::{Copied, Substitutions, copy_factories, is_copy};
use crate::ts::constraints::described::{
    Capture, Described, ExternalOrigin, Obj, Token, describe_or_copy, describe_program,
};
use crate::ts::constraints::{
    CALLEE_ELEMENTS, DYNAMIC_VALUE, ENUMERATED_VALUE, FlowCall, FlowRow, FlowSpan, FlowVar,
    KEYED_MEMBER, NUMERIC_ELEMENTS, TsValueFlows, lower_ts_source_value_flows,
};

use super::{FunctionPlaces, GraphBuilder, TsFileAnalysis};

/// A function node of one file, with the key its signature places derive from.
struct FunctionNode<'a> {
    function: &'a FunctionFact,
    node: SemanticNodeId,
    this: SemanticNodeId,
    ret: SemanticNodeId,
    key: Arc<str>,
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
struct FileNodes<'a> {
    functions: BTreeMap<FlowSpan, Vec<FunctionNode<'a>>>,
    callsites: BTreeMap<FlowSpan, Vec<SemanticNodeId>>,
    /// By the span that names the copy.
    copies: BTreeMap<FlowSpan, CopyNode>,
}

impl<'a> FileNodes<'a> {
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
    fn function(&self, span: FlowSpan) -> Option<&FunctionNode<'a>> {
        match self.functions.get(&span).map(Vec::as_slice) {
            Some([function]) => Some(function),
            _ => None,
        }
    }

    /// The call site with this span, when exactly one node has it.
    fn callsite(&self, span: FlowSpan) -> Option<SemanticNodeId> {
        match self.callsites.get(&span).map(Vec::as_slice) {
            Some([node]) => Some(*node),
            _ => None,
        }
    }
}

/// Constraints the projection adds once every file is read, after the ones
/// it replaces are removed.
#[derive(Default)]
struct Pending {
    constraints: Vec<(ConstraintKind, String)>,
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
    capture_reads: Vec<((usize, FlowVar), SemanticNodeId, String)>,
}

impl GraphBuilder {
    /// Projects the value flow of every TS/JS file; see the module docs.
    pub(super) fn project_ts_value_flows(
        &mut self,
        db: &impl AnalysisHost,
        ts_analyses: Option<&[TsFileAnalysis]>,
        places: HashMap<FunctionId, FunctionPlaces>,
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

        let mut nodes = BTreeMap::<FileId, FileNodes<'_>>::new();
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
            nodes
                .entry(function.file)
                .or_default()
                .functions
                .entry((function.span.start_byte, function.span.end_byte))
                .or_default()
                .push(FunctionNode {
                    function,
                    node,
                    this,
                    ret,
                    key,
                });
        }
        drop(places);
        for &(file, _) in &flows {
            nodes.entry(file).or_default();
        }
        let mut sites = Vec::new();
        for site in db.call_sites() {
            if !site.language.is_ts_family() {
                continue;
            }
            let Some(node) = self.inner.callsite_node(site.id) else {
                continue;
            };
            let span = (site.span.start_byte, site.span.end_byte);
            nodes
                .entry(site.file)
                .or_default()
                .callsites
                .entry(span)
                .or_default()
                .push(node);
            sites.push((site.file, span, node, interner.resolve(site.stable_key)));
        }
        if nodes.is_empty() {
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
        let (mut requests, links): (Vec<_>, Vec<_>) = flows
            .iter()
            .enumerate()
            .map(|(index, (file, file_flows))| {
                file_flows
                    .requests
                    .iter()
                    .map(|request| {
                        let lowered = |target: &usize| flows[*target].1.lowered;
                        let mut candidates = targets
                            .get(&(*file, request.specifier.as_ref(), request.syntax))
                            .into_iter()
                            .flatten();
                        let (Some((target, alternatives)), None) =
                            (candidates.next(), candidates.next())
                        else {
                            return (None, Vec::new());
                        };
                        // Keep local resolution even when the file could not
                        // be lowered. Its name must not select a package model.
                        match *target {
                            Some(target) if packages[target] != packages[index] => {
                                (None, Some(target).filter(lowered).into_iter().collect())
                            }
                            Some(target) => (Some(target), Vec::new()),
                            None => (None, alternatives.iter().copied().filter(lowered).collect()),
                        }
                    })
                    .unzip::<_, _, Vec<_>, Vec<_>>()
            })
            .unzip();
        let request_target =
            |file: usize, request: u32| requests[file].get(request as usize).copied().flatten();
        // Factories are copied for each call site the solve finds them called
        // from, and the program is solved again with the copies.
        let flow_refs = flows.iter().map(|(_, flows)| *flows).collect::<Vec<_>>();
        // A package's graph knows the calls of its own files alone, so only
        // those run copies: the program then answers as the stitch of its
        // packages' graphs.
        let copying = describe_or_copy(
            &flow_refs,
            |file, span| nodes[&file_ids[file]].function(span).is_some(),
            request_target,
            |mut reaching| {
                reaching.retain(|reach| packages[reach.file] == packages[reach.factory_file]);
                for reach in &mut reaching {
                    let pkg = packages[reach.factory_file];
                    reach
                        .callable_args
                        .retain(|&(_, fn_file, _)| packages[fn_file as usize] == pkg);
                }
                let copied = copy_factories(&flow_refs, &reaching, &packages);
                copied.any().then_some(copied)
            },
        );
        let (described_alone, copied) = match copying {
            Ok(described) => (Some(described), Copied::none(flow_refs.len())),
            Err(copied) => (None, copied),
        };
        let flows = flows
            .iter()
            .zip(&copied.flows)
            .map(|(&(file, original), copy)| (file, copy.as_ref().unwrap_or(original)))
            .collect::<Vec<_>>();
        let mut next_place = self.inner.next_place_id();
        for (index, &(file, file_flows)) in flows.iter().enumerate() {
            for (&copy, original) in &file_flows.copied_functions {
                let Some(function) = nodes
                    .get(&file)
                    .and_then(|file_nodes| file_nodes.function(*original))
                    .map(|function| function.node)
                else {
                    continue;
                };
                let key = format!("{}#copy#{}:{}", file_paths[index], copy.0, copy.1);
                let node = self.value_flow_place(interner, &mut next_place, key.clone());
                nodes.entry(file).or_default().copies.insert(
                    copy,
                    CopyNode {
                        node,
                        function,
                        key,
                    },
                );
            }
        }
        let flow_refs = flows.iter().map(|(_, flows)| *flows).collect::<Vec<_>>();
        let described = described_alone.unwrap_or_else(|| {
            describe_program(
                &flow_refs,
                &copied.substitutions,
                |file, span| nodes[&file_ids[file]].value(span).is_some(),
                request_target,
            )
        });
        // The graph cannot link a module place from an unlowered file.
        // Project its imports as open values after deciding package identity.
        for request in requests.iter_mut().flatten() {
            if request.is_some_and(|target| !flow_refs[target].lowered) {
                *request = None;
            }
        }
        let earlier_callees = self
            .inner
            .constraints()
            .iter()
            .filter_map(|constraint| match constraint.kind {
                ConstraintKind::CallConstraint {
                    callsite,
                    callee: Some(_),
                    ..
                } => Some(callsite),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let mut results_by_callsite = BTreeMap::<SemanticNodeId, Vec<SemanticNodeId>>::new();
        for constraint in self.inner.constraints() {
            if let ConstraintKind::CallConstraint {
                callsite,
                result: Some(result),
                ..
            } = constraint.kind
            {
                results_by_callsite
                    .entry(callsite)
                    .or_default()
                    .push(result);
            }
        }

        let mut pending = Pending::default();
        let mut described_sites = HashSet::<(FileId, FlowSpan)>::new();
        let max_params = flows
            .iter()
            .flat_map(|(_, flows)| flows.functions.iter().map(|function| function.params))
            .max()
            .unwrap_or(0);
        for (file_index, &(file, flows)) in flows.iter().enumerate() {
            if !flows.lowered {
                continue;
            }
            // A file without nodes belongs to a language the plan leaves out.
            let Some(file_nodes) = nodes.get(&file) else {
                continue;
            };
            let mut projection = FileProjection {
                builder: self,
                interner,
                path: db.path_for(file),
                nodes: file_nodes,
                all_nodes: &nodes,
                file_ids: &file_ids,
                file_paths: &file_paths,
                file_index,
                requests: &requests[file_index],
                links: &links[file_index],
                substitutions: &copied.substitutions[file_index],
                earlier_callees: &earlier_callees,
                places: HashMap::new(),
                next_place: &mut next_place,
                pending: &mut pending,
                rows: 0,
                held_field: None,
                direct_targets: HashSet::new(),
                identity_buf: String::new(),
            };
            projection.project(flows, &described[file_index], &results_by_callsite);
            described_sites.extend(flows.calls.iter().map(|call| (file, call.site)));
        }

        for (input, dst, key) in pending.capture_reads.drain(..) {
            if let Some(&src) = pending.capture_sources.get(&input) {
                pending
                    .constraints
                    .push((ConstraintKind::CopyEdge { dst, src }, key));
            }
        }

        // A call the rows do not describe may call a lowered function with
        // anything: it passes open values to every parameter and to `this`.
        let open = self.value_flow_place(interner, &mut next_place, "guard#open");
        for (file, span, node, site_key) in sites {
            if described_sites.contains(&(file, span)) {
                continue;
            }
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
        }

        let Pending {
            constraints,
            named,
            returns,
            shared,
            ..
        } = pending;
        // At a site copies share, the earlier calls bind at a place of their
        // own as well: it holds what the earlier projections wrote into the
        // site, and the calls name their callees at the site still.
        let mut places = BTreeMap::new();
        let mut added = Vec::new();
        let mut moved = Vec::new();
        for (at, constraint) in self.inner.constraints().iter().enumerate() {
            let key = || interner.resolve(constraint.stable_key).to_string();
            match &constraint.kind {
                ConstraintKind::CopyEdge { dst, .. }
                | ConstraintKind::Alloc { dst, .. }
                | ConstraintKind::FieldLoad { dst, .. }
                    if shared.contains(dst) && !named.contains(dst) =>
                {
                    added.push((at, *dst, key()));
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
                    moved.push((at, *callsite, key()));
                }
                _ => {}
            }
        }
        let mut place_of = |builder: &mut Self, site: SemanticNodeId| {
            *places.entry(site).or_insert_with(|| {
                let key = interner
                    .resolve(builder.inner.node_key_for(site))
                    .to_string();
                builder.value_flow_place(interner, &mut next_place, format!("shared#{key}"))
            })
        };
        let mut extra = Vec::with_capacity(added.len() + moved.len());
        for (at, site, key) in added {
            let place = place_of(self, site);
            let mut fact = self.inner.constraints()[at].clone();
            match &mut fact.kind {
                ConstraintKind::CopyEdge { dst, .. }
                | ConstraintKind::Alloc { dst, .. }
                | ConstraintKind::FieldLoad { dst, .. } => *dst = place,
                _ => continue,
            }
            fact.stable_key = interner.intern(format!("{key}#shared"));
            extra.push(fact);
        }
        for (at, site, key) in moved {
            let place = place_of(self, site);
            let fact = &mut self.inner.constraints_mut()[at];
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
                    stable_key: interner.intern(format!("{key}#site")),
                    ..fact.clone()
                });
            }
        }
        self.inner.constraints_mut().extend(extra);
        self.inner
            .retain_constraints(|constraint| match &constraint.kind {
                ConstraintKind::CopyEdge { dst, .. } => {
                    !(named.contains(dst)
                        || (returns.contains(dst)
                            && constraint.precision == PointsToPrecision::SummaryProjected))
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
            });
        self.inner.push_constraints(interner, constraints);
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
struct FileProjection<'b, 'n> {
    builder: &'b mut GraphBuilder,
    interner: &'b StableKeyInterner,
    path: String,
    nodes: &'n FileNodes<'n>,
    all_nodes: &'n BTreeMap<FileId, FileNodes<'n>>,
    file_ids: &'n [FileId],
    file_paths: &'n [String],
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
    next_place: &'b mut u64,
    pending: &'b mut Pending,
    rows: usize,
    /// The place [`Self::held_field`] made, once it has.
    held_field: Option<SemanticNodeId>,
    direct_targets: HashSet<(FlowSpan, SemanticNodeId)>,
    identity_buf: String,
}

impl FileProjection<'_, '_> {
    fn project(
        &mut self,
        flows: &TsValueFlows,
        described: &Described,
        results_by_callsite: &BTreeMap<SemanticNodeId, Vec<SemanticNodeId>>,
    ) {
        let nodes = self.nodes;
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
            let Some(node) = nodes.function(function.span) else {
                continue;
            };
            self.push(ConstraintKind::Invocation {
                node: node.node,
                call: function.invocable.call,
                construct: function.invocable.construct,
            });
            self.pending.returns.insert(node.ret);
            self.push(ConstraintKind::CopyEdge {
                dst: node.ret,
                src: prim,
            });
            self.push(ConstraintKind::CopyEdge {
                dst: node.this,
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
                FlowRow::Load { dst, base, field } => ConstraintKind::FieldLoad {
                    dst: self.var(*dst, true),
                    base: self.var(*base, false),
                    field: if field.as_ref() == NUMERIC_ELEMENTS {
                        "$elements".into()
                    } else {
                        field.to_string()
                    },
                },
                FlowRow::Store {
                    base, field, src, ..
                } => ConstraintKind::FieldStore {
                    base: self.var(*base, false),
                    field: if field.as_ref() == NUMERIC_ELEMENTS {
                        "$elements".into()
                    } else {
                        field.to_string()
                    },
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
            let Some(function) = nodes.value(span) else {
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
            self.push(ConstraintKind::FieldLoad {
                dst,
                base,
                field: field.to_string(),
            });
        }

        for &(span, file, var) in &described.receiver_reads {
            let dst = self.var(FlowVar::This(span), true);
            self.capture(file, var, dst);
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
            if let Some(src) = nodes.value(*span) {
                self.push(ConstraintKind::CopyEdge { dst: sink, src });
            }
        }
        for object in &described.escaped_objects {
            let src = self.token_value(Token::Object(self.file_index as u32, *object));
            self.push(ConstraintKind::CopyEdge { dst: sink, src });
        }
    }

    fn call(
        &mut self,
        index: usize,
        call: &FlowCall,
        (in_copy, shared): (bool, bool),
        described: &Described,
        results_by_callsite: &BTreeMap<SemanticNodeId, Vec<SemanticNodeId>>,
    ) {
        if let Some(source) = self.nodes.callsite(call.site) {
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
            if let Some(source) = self.nodes.callsite(call.site) {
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
            let (arguments, spread_from) = self.call_arguments(index, call, described);
            let result = self.var(call.result, true);
            self.push(ConstraintKind::CallConstraint {
                callsite,
                callee: Some(callee),
                receiver,
                arguments,
                spread_from,
                result: Some(result),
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
        let real_site = self.nodes.callsite(call.site);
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
        self.push(ConstraintKind::CallConstraint {
            callsite,
            callee: Some(callee),
            receiver,
            arguments,
            spread_from,
            result: Some(result),
        });
        for substitution in self.substitutions.get(&call.site).into_iter().flatten() {
            let file_nodes = &self.all_nodes[&self.file_ids[substitution.file as usize]];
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
            self.pending.capture_reads.push(((file, var), dst, key));
        }
    }

    fn call_receiver(
        &mut self,
        index: usize,
        call: &FlowCall,
        described: &Described,
    ) -> Option<SemanticNodeId> {
        if let Some(inputs) = described.bound_inputs.get(&index)
            && !inputs.receivers.is_empty()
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
        self.all_nodes[&self.file_ids[file as usize]].value(span)
    }

    /// The function a call of the value of `file` at `span` runs: the
    /// function itself, or the one a copy was made of.
    fn function_target(&self, file: u32, span: FlowSpan) -> Option<SemanticNodeId> {
        let nodes = &self.all_nodes[&self.file_ids[file as usize]];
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
        let Some(copy) = self.nodes.copies.get(&span) else {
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
        let key = self.nodes.copies.get(&span)?.key.clone();
        Some(
            self.builder
                .value_flow_place(self.interner, self.next_place, format!("{key}#{kind}")),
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
        let object = self.builder.value_flow_place(
            self.interner,
            self.next_place,
            format!("{}#object#held", self.path),
        );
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
        let nodes = self.nodes;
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
                    this.builder.value_flow_place(
                        this.interner,
                        this.next_place,
                        format!(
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
            FlowVar::Function(span) if is_copy(span) => match nodes.value(span) {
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
            FlowVar::Function(span) => match nodes.function(span) {
                Some(function) => function.node,
                None => self.var(missing, written),
            },
            FlowVar::Param(span, position) => match nodes.function(span) {
                Some(function) => self.builder.intern_node(
                    self.interner,
                    NodeKind::FunctionParam(function.function.id, position),
                    node_key_from_identity(
                        "function_param",
                        &format!("{}#{position}", function.key),
                    ),
                ),
                None => self.var(missing, written),
            },
            FlowVar::This(span) => match nodes.function(span) {
                Some(function) => function.this,
                None => self.var(missing, written),
            },
            FlowVar::Return(span) => match nodes.function(span) {
                Some(function) => function.ret,
                None => self.var(missing, written),
            },
            FlowVar::Rest(span) => match nodes.function(span) {
                Some(function) => self.builder.intern_node(
                    self.interner,
                    NodeKind::FunctionRest(function.function.id),
                    node_key_from_identity("function_rest", &function.key),
                ),
                None => self.var(missing, written),
            },
        };
        self.places.insert((var, written), node);
        node
    }

    fn object_place(&mut self, file: usize, object: Obj) -> SemanticNodeId {
        self.identity_buf.clear();
        self.identity_buf.push_str(&self.file_paths[file]);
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
        self.builder
            .value_flow_place(self.interner, self.next_place, &self.identity_buf)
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
        let source = self.nodes.callsite(call.site);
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
        self.identity_buf.push_str(&self.path);
        self.identity_buf.push('#');
        self.identity_buf.push_str(local);
        self.builder
            .value_flow_place(self.interner, self.next_place, &self.identity_buf)
    }

    fn place_fmt(&mut self, args: std::fmt::Arguments<'_>) -> SemanticNodeId {
        self.identity_buf.clear();
        self.identity_buf.push_str(&self.path);
        self.identity_buf.push('#');
        let _ = self.identity_buf.write_fmt(args);
        self.builder
            .value_flow_place(self.interner, self.next_place, &self.identity_buf)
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
            scope: self.path.clone(),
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
    }
}
