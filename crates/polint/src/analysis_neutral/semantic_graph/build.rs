use std::collections::BTreeSet;

use foldhash::HashMap;
use rayon::prelude::*;

use crate::analysis_api::{FactFamily, FunctionFact, PackageFact, write_stable_key_text};
use crate::internal_core::{FileId, FunctionId, StableKeyId, StableKeyInterner};

use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::adaptation::store::AdaptationModelStore;
use crate::analysis_neutral::calls::facts::{CallCallee, CallSiteFact};
use crate::analysis_neutral::ids::{CallSiteId, PlaceId, ScopeId, SemanticNodeId};
use crate::analysis_neutral::points_to::facts::{PointsToPrecision, PointsToStatus};
use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
use crate::analysis_neutral::semantic_graph::facts::{
    EdgeKind, NodeKind, SemanticEdgeFact, SemanticNodeFact, SemanticPrecision,
};
use crate::analysis_neutral::semantic_graph::store::SemanticGraphOutput;
use crate::analysis_neutral::values::facts::{ValueKind, ValueSubject};

#[doc(hidden)]
#[derive(Default)]
pub struct SemanticGraphBuilder {
    nodes: Vec<SemanticNodeFact>,
    edges: Vec<SemanticEdgeFact>,
    constraints: Vec<ConstraintFact>,
    /// node stable key -> pre-sort SemanticNodeId, so a node identity is projected
    /// at most once and edges/constraints can resolve their endpoints.
    node_by_key: HashMap<StableKeyId, SemanticNodeId>,
    // Record the result of interning, including when two source rows map
    // to the same stable key. Later projections need only the local handle.
    functions: HashMap<FunctionId, SemanticNodeId>,
    callsites: HashMap<CallSiteId, SemanticNodeId>,
    key_text: String,
    /// A language whose functions, packages, call sites, scopes and values the
    /// projections leave out: a run that derives no points-to facts for it has
    /// no reader for them.
    excluded_language: Option<crate::internal_core::Language>,
}

/// The `origin` of a constraint projected from a TypeScript direct binding.
pub(crate) const TS_DIRECT_BINDING_ORIGIN: &str = "ts_direct_binding";

impl SemanticGraphBuilder {
    pub fn intern_node(
        &mut self,
        interner: &StableKeyInterner,
        kind: NodeKind,
        stable_key_text: String,
    ) -> SemanticNodeId {
        let stable_key = interner.intern(stable_key_text);
        *self.node_by_key.entry(stable_key).or_insert_with(|| {
            let id = SemanticNodeId(self.nodes.len() as u64);
            self.nodes.push(SemanticNodeFact {
                id,
                kind,
                // A derived graph node starts with conservative precision.
                precision: SemanticPrecision::Conservative,
                stable_key,
            });
            id
        })
    }

    /// Interns a value-flow synthetic place node using the builder's reusable
    /// key scratch buffer and a single interner + map lookup.
    pub(crate) fn intern_value_flow_place(
        &mut self,
        interner: &StableKeyInterner,
        next_place: &mut u64,
        identity: &str,
    ) -> SemanticNodeId {
        write_stable_key_text(
            &mut self.key_text,
            FactFamily::Scope,
            &mut [("node_kind", "value_flow"), ("identity", identity)],
        );
        let stable_key = interner.intern(self.key_text.as_str());
        *self.node_by_key.entry(stable_key).or_insert_with(|| {
            let place = PlaceId(*next_place);
            *next_place += 1;
            let id = SemanticNodeId(self.nodes.len() as u64);
            self.nodes.push(SemanticNodeFact {
                id,
                kind: NodeKind::Place(place),
                precision: SemanticPrecision::Conservative,
                stable_key,
            });
            id
        })
    }

    pub fn push_edge(
        &mut self,
        interner: &StableKeyInterner,
        kind: EdgeKind,
        source: SemanticNodeId,
        target: SemanticNodeId,
    ) {
        // Edge stable key is composed from (edge-kind label, source node stable key,
        // target node stable key) — never dense IDs (D-06). Resolve the endpoint
        // stable keys from the interned node table.
        let source_key = self.node_key_for(source);
        let target_key = self.node_key_for(target);
        {
            let keys = interner.read_view();
            write_stable_key_text(
                &mut self.key_text,
                FactFamily::Reference,
                &mut [
                    ("edge_kind", kind.as_str()),
                    ("source", keys.text(source_key)),
                    ("target", keys.text(target_key)),
                ],
            );
        }
        let stable_key = interner.intern(self.key_text.as_str());
        self.edges.push(SemanticEdgeFact {
            id: Default::default(),
            source,
            target,
            kind,
            precision: SemanticPrecision::Conservative,
            stable_key,
        });
    }

    pub fn push_constraint(
        &mut self,
        interner: &StableKeyInterner,
        kind: ConstraintKind,
        identity: &str,
    ) {
        self.push_constraint_with_precision(
            interner,
            kind,
            identity,
            PointsToPrecision::FlowInsensitive,
        );
    }

    /// A constraint projected from a fact of another analysis, with that analysis
    /// named in the key: the identity, a fact's own key, is embedded by digest
    /// when long, so the key would not otherwise say where the constraint came
    /// from.
    pub(crate) fn push_constraint_with_origin(
        &mut self,
        interner: &StableKeyInterner,
        kind: ConstraintKind,
        identity: &str,
        origin: &'static str,
    ) {
        self.push_constraint_parts(
            interner,
            kind,
            identity,
            Some(origin),
            PointsToPrecision::FlowInsensitive,
        );
    }

    pub(crate) fn push_constraint_with_precision(
        &mut self,
        interner: &StableKeyInterner,
        kind: ConstraintKind,
        identity: &str,
        precision: PointsToPrecision,
    ) {
        self.push_constraint_parts(interner, kind, identity, None, precision);
    }

    fn push_constraint_parts(
        &mut self,
        interner: &StableKeyInterner,
        kind: ConstraintKind,
        identity: &str,
        origin: Option<&'static str>,
        precision: PointsToPrecision,
    ) {
        write_constraint_key(&mut self.key_text, &kind, identity, origin);
        let stable_key = interner.intern(self.key_text.as_str());
        self.constraints.push(ConstraintFact {
            id: Default::default(),
            kind,
            status: PointsToStatus::Present,
            precision,
            stable_key,
        });
    }

    /// Pushes flow-insensitive constraints in the order given. Their keys are
    /// written in parallel and interned in that order, so the interner sees the
    /// keys a push of each one would give.
    pub(crate) fn push_constraints(
        &mut self,
        interner: &StableKeyInterner,
        constraints: Vec<(ConstraintKind, String)>,
    ) {
        let keys = constraints
            .par_iter()
            .map(|(kind, identity)| {
                let mut text = String::new();
                write_constraint_key(&mut text, kind, identity, None);
                text
            })
            .collect::<Vec<_>>();
        let interned = interner.intern_batch(&keys);
        self.constraints.reserve(constraints.len());
        for ((kind, _), stable_key) in constraints.into_iter().zip(interned) {
            self.constraints.push(ConstraintFact {
                id: Default::default(),
                kind,
                status: PointsToStatus::Present,
                precision: PointsToPrecision::FlowInsensitive,
                stable_key,
            });
        }
    }

    /// Pushes pre-keyed constraints preserving each entry's status, precision,
    /// and stable key text.
    #[cfg(feature = "lang-typescript")]
    pub(crate) fn push_raw_constraints(
        &mut self,
        interner: &StableKeyInterner,
        constraints: Vec<(ConstraintKind, PointsToStatus, PointsToPrecision, String)>,
    ) {
        let keys: Vec<&str> = constraints
            .iter()
            .map(|(_, _, _, key)| key.as_str())
            .collect();
        let interned = interner.intern_batch(&keys);
        self.constraints.reserve(constraints.len());
        for ((kind, status, precision, _), stable_key) in constraints.into_iter().zip(interned) {
            self.constraints.push(ConstraintFact {
                id: Default::default(),
                kind,
                status,
                precision,
                stable_key,
            });
        }
    }

    /// Node IDs are indices into the builder's insertion-ordered table.
    pub(crate) fn node_key_for(&self, id: SemanticNodeId) -> StableKeyId {
        self.nodes[id.0 as usize].stable_key
    }

    /// Stable keys of every pre-sort node, indexed by pre-sort [`SemanticNodeId`].
    pub(crate) fn node_keys(&self) -> Vec<StableKeyId> {
        self.nodes.iter().map(|node| node.stable_key).collect()
    }

    /// Look up a pre-sort node by its composed stable-key text.
    fn node_for_key(&self, interner: &StableKeyInterner, key: &str) -> Option<SemanticNodeId> {
        self.node_by_key.get(&interner.intern(key)).copied()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// The constraints projected so far, in projection order.
    pub(crate) fn constraints(&self) -> &[ConstraintFact] {
        &self.constraints
    }

    /// The constraints projected so far, to rewrite in place.
    pub(crate) fn constraints_mut(&mut self) -> &mut Vec<ConstraintFact> {
        &mut self.constraints
    }

    /// Keeps only the constraints `keep` accepts: a later projection that
    /// describes a value completely replaces what earlier ones said about it.
    pub(crate) fn retain_constraints(&mut self, keep: impl FnMut(&ConstraintFact) -> bool) {
        self.constraints.retain(keep);
    }

    /// A place id past every place node projected so far, for places that
    /// stand for no MIR place.
    pub(crate) fn next_place_id(&self) -> u64 {
        self.nodes
            .iter()
            .filter_map(|node| match node.kind {
                NodeKind::Place(place) => Some(place.0 + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// An object token id past every abstract-object node projected so far.
    #[cfg(feature = "lang-typescript")]
    pub(crate) fn next_object_token_id(&self) -> u64 {
        self.nodes
            .iter()
            .filter_map(|node| match node.kind {
                NodeKind::AbstractObject(object) => Some(object.0 + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    // -- node projection ----------------------------------------------------

    /// Leaves `language` out of every projection; see `excluded_language`.
    pub fn exclude_language(&mut self, language: crate::internal_core::Language) {
        self.excluded_language = Some(language);
    }

    fn projects(&self, language: crate::internal_core::Language) -> bool {
        self.excluded_language != Some(language)
    }

    pub fn project_nodes(&mut self, db: &impl AnalysisHost) {
        let interner_handle = db.stable_key_interner();
        let interner = &interner_handle;
        self.functions.reserve(db.functions().len());
        self.callsites.reserve(db.call_sites().len());
        for function in db.functions() {
            if !self.projects(function.language) {
                continue;
            }
            let key = function_node_key(db, function);
            let node = self.intern_node(interner, NodeKind::Function(function.id), key);
            self.functions.insert(function.id, node);
        }
        for package in db.packages() {
            if !self.projects(package.language) {
                continue;
            }
            let key = package_node_key(db, package);
            self.intern_node(interner, NodeKind::Package(package.id), key);
        }
        for site in db.call_sites() {
            if !self.projects(site.language) {
                continue;
            }
            let key = node_key_from_identity("callsite", &interner.resolve(site.stable_key));
            let node = self.intern_node(interner, NodeKind::Callsite(site.id), key);
            self.callsites.insert(site.id, node);
        }
        for scope in db.semantic_scopes() {
            if !self.projects(scope.language) {
                continue;
            }
            let key = node_key_from_identity("scope", &interner.resolve(scope.stable_key));
            self.intern_node(interner, NodeKind::Scope(ScopeId(scope.id.0)), key);
        }
    }

    pub(crate) fn function_node(&self, id: FunctionId) -> Option<SemanticNodeId> {
        self.functions.get(&id).copied()
    }

    pub(crate) fn callsite_node(&self, id: CallSiteId) -> Option<SemanticNodeId> {
        self.callsites.get(&id).copied()
    }

    // -- call edges + call constraints --------------------------------------

    pub fn project_call_edges_and_constraints(&mut self, db: &impl AnalysisHost) {
        self.project_call_edges_and_constraints_excluding(db, &BTreeSet::new());
    }

    /// Projects `EdgeKind::Call` for every projected call site and emits base
    /// `CallConstraint` rows except for TS/JS call sites in `excluded_ts_files`
    /// (whose call constraints are supplied by a prepared package-graph projection).
    pub(crate) fn project_call_edges_and_constraints_excluding(
        &mut self,
        db: &impl AnalysisHost,
        excluded_ts_files: &BTreeSet<FileId>,
    ) {
        let interner_handle = db.stable_key_interner();
        let interner = &interner_handle;
        let place_key_by_id: HashMap<_, _> = db
            .mir_places()
            .iter()
            .map(|place| (place.id, place.stable_key))
            .collect();

        for site in db.call_sites() {
            if !self.projects(site.language) {
                continue;
            }
            let site_stable_key = interner.resolve(site.stable_key);
            let Some(callsite_node) = self.callsite_node(site.id) else {
                continue;
            };
            // Call edge: caller function node -> callsite node, only where the caller
            // resolves to a projected function node (honest: no fabricated endpoints).
            if let Some(caller_node) = self.function_node(site.caller) {
                self.push_edge(interner, EdgeKind::Call, caller_node, callsite_node);
            }
            if site.language.is_ts_family() && excluded_ts_files.contains(&site.file) {
                continue;
            }
            // CallConstraint anchored at the callsite node — one per call site.
            let constraint = if site.language.is_ts_family() {
                self.ts_call_constraint(interner, &place_key_by_id, site, callsite_node)
            } else {
                ConstraintKind::call_at(callsite_node)
            };
            self.push_constraint(interner, constraint, &site_stable_key);
        }
    }

    /// The call shape of a TS call site: its callee value, receiver and result,
    /// each where the site names a place with a stable identity. Arguments
    /// stay empty: the MIR argument list leaves out arguments that lower to no
    /// place and does not mark a spread, so its indexes are not positions.
    fn ts_call_constraint(
        &mut self,
        interner: &StableKeyInterner,
        place_key_by_id: &HashMap<PlaceId, StableKeyId>,
        site: &CallSiteFact,
        callsite: SemanticNodeId,
    ) -> ConstraintKind {
        let mut place_node = |place: PlaceId| {
            place_key_by_id.get(&place).map(|stable| {
                self.intern_node(
                    interner,
                    NodeKind::Place(place),
                    place_node_key(&interner.resolve(*stable)),
                )
            })
        };
        let callee = match site.callee {
            CallCallee::FunctionValue { place } => place_node(place),
            _ => None,
        };
        ConstraintKind::CallConstraint {
            callsite,
            callee,
            receiver: site.receiver.and_then(&mut place_node),
            arguments: Vec::new(),
            spread_from: None,
            result: site.result.and_then(&mut place_node),
        }
    }

    // -- adaptation model constraints --------------------------------------

    pub fn project_adaptation_models(
        &mut self,
        interner: &StableKeyInterner,
        adaptation_models: &AdaptationModelStore,
    ) {
        for accepted in adaptation_models.accepted() {
            let fact = &accepted.fact;
            let (Some(&source), Some(&target)) = (
                self.node_by_key.get(&interner.intern(&fact.source_pattern)),
                self.node_by_key.get(&interner.intern(&fact.target_pattern)),
            ) else {
                continue;
            };
            self.push_constraint(
                interner,
                ConstraintKind::ModelEdge {
                    source,
                    target,
                    language: fact.language.as_str().to_string(),
                    scope: fact.scope.clone(),
                    confidence: fact.confidence.as_str().to_string(),
                    evidence: fact.evidence.clone(),
                },
                &interner.resolve(fact.stable_key),
            );
        }
    }

    // -- neutral containment edges ------------------------------------------

    pub fn project_member_of_edges(&mut self, db: &impl AnalysisHost) {
        let interner = db.stable_key_interner();
        let package_nodes: HashMap<_, _> = db
            .packages()
            .iter()
            .filter_map(|package| {
                self.node_for_key(&interner, &package_node_key(db, package))
                    .map(|node| (package.id, node))
            })
            .collect();

        for scope in db.semantic_scopes() {
            if !self.projects(scope.language) {
                continue;
            }
            let Some(package) = scope.package else {
                continue;
            };
            let scope_key = node_key_from_identity("scope", &interner.resolve(scope.stable_key));
            let Some(scope_node) = self.node_for_key(&interner, &scope_key) else {
                continue;
            };
            if let Some(&package_node) = package_nodes.get(&package) {
                self.push_edge(&interner, EdgeKind::MemberOf, scope_node, package_node);
            }
        }
    }

    // -- value-derived constraints (CopyEdge) -------------------------------
    //
    // `Alloc` constraints are NOT emitted here: the abstract-object endpoint is a
    // `NodeKind::AbstractObject(ObjectTokenId)`, but `ValueFact` allocations carry an
    // `AllocationTokenId` (a distinct identity family with no honest 1:1 mapping at
    // this layer). Synthesizing an object node from an allocation token would
    // fabricate an endpoint, so real `Alloc` emission is deferred to a later plan
    // that wires the object-token bridge (D-07 honesty), rather than inflating recall.

    pub fn project_value_constraints(&mut self, db: &impl AnalysisHost) {
        self.project_value_constraints_excluding(db, &BTreeSet::new());
    }

    /// Projects base `CopyEdge` value constraints except for TS/JS value facts
    /// belonging to `excluded_ts_files` (covered by a prepared package-graph projection).
    pub(crate) fn project_value_constraints_excluding(
        &mut self,
        db: &impl AnalysisHost,
        excluded_ts_files: &BTreeSet<FileId>,
    ) {
        let interner_handle = db.stable_key_interner();
        let interner = &interner_handle;
        // `PlaceId` -> the place's own content-stable key. Keying a Place node by the
        // *place* identity (not the owning value fact) means the SAME place referenced
        // by different value facts maps to ONE node, so the solver can unify
        // copy chains through a shared place. A place absent from the MIR place table
        // has no honest stable identity at this layer, so its copy is skipped rather
        // than fabricated (D-07), mirroring the Alloc/Field deferrals.
        let place_key_by_id: HashMap<_, _> = db
            .mir_places()
            .iter()
            .map(|place| (place.id, place.stable_key))
            .collect();

        for value in db.value_facts() {
            if !self.projects(value.language) {
                continue;
            }
            if value.language.is_ts_family()
                && value
                    .file
                    .is_some_and(|file| excluded_ts_files.contains(&file))
            {
                continue;
            }
            // Only project where the value's subject is a concrete place — that is the
            // `dst` of the copy relationship.
            let ValueSubject::Place(dst_place) = value.subject else {
                continue;
            };

            // `dst <- src`: a value copy from another concrete place.
            let src_place = match &value.kind {
                ValueKind::PlaceRef(src) | ValueKind::CallReturn(src) => src,
                _ => continue,
            };

            // Both endpoints must resolve to a place with an honest, shared stable
            // identity; otherwise skip rather than fabricate a per-fact place node.
            let (Some(dst_stable), Some(src_stable)) = (
                place_key_by_id.get(&dst_place),
                place_key_by_id.get(src_place),
            ) else {
                continue;
            };

            let dst_node = self.intern_node(
                interner,
                NodeKind::Place(dst_place),
                place_node_key(&interner.resolve(*dst_stable)),
            );
            let src_node = self.intern_node(
                interner,
                NodeKind::Place(*src_place),
                place_node_key(&interner.resolve(*src_stable)),
            );
            self.push_constraint(
                interner,
                ConstraintKind::CopyEdge {
                    dst: dst_node,
                    src: src_node,
                },
                &interner.resolve(value.stable_key),
            );
        }
    }

    pub fn into_output(self) -> SemanticGraphOutput {
        SemanticGraphOutput {
            nodes: self.nodes,
            edges: self.edges,
            constraints: self.constraints,
        }
    }
}

pub(crate) fn write_constraint_key(
    text: &mut String,
    kind: &ConstraintKind,
    identity: &str,
    origin: Option<&'static str>,
) {
    let mut parts = [
        ("constraint_kind", kind.as_str()),
        ("identity", identity),
        ("origin", origin.unwrap_or_default()),
    ];
    let len = 2 + usize::from(origin.is_some());
    write_stable_key_text(text, FactFamily::PointsToConstraint, &mut parts[..len]);
}

/// Compose a function node key from its stable source identity.
fn function_node_key(db: &impl AnalysisHost, function: &FunctionFact) -> String {
    let path = db.path_for(function.file);
    let mut text = String::new();
    write_stable_key_text(
        &mut text,
        FactFamily::Function,
        &mut [
            ("node_kind", "function"),
            ("path", &path),
            ("name", &function.name),
            ("span", &span_identity(&function.span)),
        ],
    );
    text
}

pub fn package_node_key(db: &impl AnalysisHost, package: &PackageFact) -> String {
    let path = db.path_for(package.file);
    let mut text = String::new();
    write_stable_key_text(
        &mut text,
        FactFamily::Package,
        &mut [
            ("node_kind", "package"),
            ("path", &path),
            ("name", &package.name),
        ],
    );
    text
}

pub fn node_key_from_identity(node_kind: &str, identity: &str) -> String {
    node_identity_key(FactFamily::Scope, node_kind, identity)
}

pub(crate) fn write_node_key_from_identity(out: &mut String, node_kind: &str, identity: &str) {
    write_stable_key_text(
        out,
        FactFamily::Scope,
        &mut [("node_kind", node_kind), ("identity", identity)],
    );
}

pub fn place_node_key(place_stable_key: &str) -> String {
    node_identity_key(FactFamily::Place, "place", place_stable_key)
}

fn node_identity_key(family: FactFamily, kind: &str, identity: &str) -> String {
    let mut text = String::new();
    write_stable_key_text(
        &mut text,
        family,
        &mut [("node_kind", kind), ("identity", identity)],
    );
    text
}

fn span_identity(span: &crate::internal_core::Span) -> String {
    format!("{}:{}..{}", span.file.0, span.start_byte, span.end_byte)
}
