//! Stitches the package graphs of a program into the answers of the whole
//! program.
//!
//! The steps:
//!
//! 1. Refuse a graph whose solve its budget cut short or whose boundary is
//!    invalid.
//! 2. Name every node by its package and its text (`<package>\0<text>`), so
//!    the graphs share no node. A package is one install: two versions of one
//!    package in a tree are two packages with two names.
//! 3. Restore each package's pre-projection base constraints and collect every
//!    file's pre-copy TS value flows in whole-relative path order.
//! 4. Replay the shared TS description, factory-copying, and value-flow
//!    projection across the joined files once, feeding cross-package import
//!    links beside open sources.
//! 5. Sort final qualified node texts, remap nodes, re-index callsite
//!    precision/evidence keys, invocations, read-only objects, signatures, and
//!    function copies, solve fresh, and refuse an over-budget union solve.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use foldhash::{HashMap, HashMapExt, HashSet};
use rayon::prelude::*;

use super::super::{
    TsPointsToCallsite, TsPointsToInputs, callsite_constraint_info, invocations, object_for_node,
    read_only_objects, site_answers, solve_ts_call_sites, var_for_node,
};
use super::TsPackageGraph;
use crate::analysis_api::ImportSyntax;
use crate::analysis_neutral::ids::{SemanticConstraintId, SemanticNodeId};
use crate::analysis_neutral::package_graph::{ConstraintEntry, ModuleValue, NodeRole, SiteEntry};
use crate::analysis_neutral::points_to::facts::{
    PointsToBudgetStatus, PointsToPrecision, PointsToStatus,
};
use crate::analysis_neutral::points_to::solver::{PointsToSignature, SignaturePlace};
use crate::analysis_neutral::semantic_graph::build::{
    write_constraint_key, write_node_key_from_identity,
};
use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
use crate::analysis_neutral::solver::budget::SolverBudget;
use crate::internal_core::StableKeyInterner;
use crate::ts::points_to::package_graph::FlowSpan;
use crate::ts::semantic_graph_build::{
    FunctionHandle, TsRequestResolution, ValueFlowFileInput, ValueFlowProjectionHost,
    project_value_flows_shared, should_retain_base_constraint,
};

/// Where the imports of a program lead: for each package, importing file,
/// specifier and syntax, the files of other packages the import may name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tree {
    pub(crate) links: BTreeMap<(String, String, String, ImportSyntax), Link>,
}

/// The files of other packages one import may name, each as its package and
/// the path inside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) files: BTreeSet<(String, String)>,
    /// Whether the ways of loading the import name different files, so no
    /// one file is its target.
    pub(crate) alternatives: bool,
}

#[cfg(feature = "lang-typescript")]
impl Tree {
    /// The tree of packages laid out on disk, each named and rooted at its
    /// install directory: every import of every graph resolved from its file
    /// the way the module graph resolves it, and each file it may name
    /// named by the package whose root holds the file most closely. A file
    /// in no package, or in the importing one, is left out, and so is an
    /// import that names one file and has none left.
    pub(crate) fn on_disk(packages: &[(&str, &std::path::Path, &TsPackageGraph)]) -> Self {
        Self::on_disk_with_config(
            packages,
            &crate::ts::module_graph::TsResolverConfig::Conservative,
        )
    }

    /// Like [`Self::on_disk`], resolving imports under an explicit
    /// [`crate::ts::module_graph::TsResolverConfig`].
    pub(crate) fn on_disk_with_config(
        packages: &[(&str, &std::path::Path, &TsPackageGraph)],
        config: &crate::ts::module_graph::TsResolverConfig,
    ) -> Self {
        use crate::ts::module_graph::DiskTarget;
        let resolver = crate::ts::module_graph::DiskResolver::with_config(config);
        let mut tree = Self::default();
        for (name, root, graph) in packages {
            for import in &graph.boundary.imports {
                let (files, alternatives) = match resolver.resolve(
                    &root.join(&import.file),
                    &import.specifier,
                    import.syntax,
                ) {
                    Some(DiskTarget::File(file)) => (vec![file], false),
                    Some(DiskTarget::Alternatives(files)) => (files, true),
                    None => continue,
                };
                Self::insert_resolved_paths(
                    &mut tree,
                    packages,
                    name,
                    import,
                    &files,
                    alternatives,
                    None,
                );
            }
        }
        tree
    }

    /// Builds a [`Tree`] reusing the pre-resolved request map from
    /// [`crate::ts::module_graph::selection::SelectionOutput`], falling back to
    /// `DiskResolver::with_config(&selection.resolver_config)` only for any
    /// request not present in `selection.resolved_requests`. Every linked target
    /// must belong to the validated selected file partition so a fallback
    /// resolution can never reintroduce a filtered or excluded file.
    pub(crate) fn from_selection(
        selection: &crate::ts::module_graph::selection::SelectionOutput,
        packages: &[(&str, &std::path::Path, &TsPackageGraph)],
    ) -> Self {
        use crate::ts::module_graph::DiskTarget;
        use crate::ts::module_graph::selection::SelectedRequestTarget;

        let allowed_files: BTreeSet<(&str, &str)> = selection
            .packages
            .iter()
            .flat_map(|pkg| {
                pkg.source_files
                    .iter()
                    .map(move |inner| (pkg.name.as_str(), inner.as_str()))
            })
            .collect();

        let mut fallback_resolver: Option<crate::ts::module_graph::DiskResolver> = None;
        let mut tree = Self::default();
        for (name, root, graph) in packages {
            for import in &graph.boundary.imports {
                let whole_rel = if *name == "." {
                    import.file.clone()
                } else {
                    format!("{name}/{}", import.file)
                };
                let (files, alternatives) = match selection.resolved_requests.get(&(
                    whole_rel,
                    import.specifier.clone(),
                    import.syntax,
                )) {
                    Some(SelectedRequestTarget::File(rel)) => {
                        (vec![selection.root.join(rel)], false)
                    }
                    Some(SelectedRequestTarget::Alternatives(rels)) => (
                        rels.iter().map(|rel| selection.root.join(rel)).collect(),
                        true,
                    ),
                    Some(SelectedRequestTarget::Open(
                        crate::ts::module_graph::selection::SelectionOpenReason::Refused(_),
                    )) => (Vec::new(), true),
                    Some(SelectedRequestTarget::Open(_)) => continue,
                    None => {
                        let resolver = fallback_resolver.get_or_insert_with(|| {
                            crate::ts::module_graph::DiskResolver::with_config(
                                &selection.resolver_config,
                            )
                        });
                        match resolver.resolve(
                            &root.join(&import.file),
                            &import.specifier,
                            import.syntax,
                        ) {
                            Some(DiskTarget::File(file)) => (vec![file], false),
                            Some(DiskTarget::Alternatives(files)) => (files, true),
                            None => continue,
                        }
                    }
                };
                Self::insert_resolved_paths(
                    &mut tree,
                    packages,
                    name,
                    import,
                    &files,
                    alternatives,
                    Some(&allowed_files),
                );
            }
        }
        tree
    }

    fn insert_resolved_paths(
        tree: &mut Self,
        packages: &[(&str, &std::path::Path, &TsPackageGraph)],
        name: &str,
        import: &crate::analysis_neutral::package_graph::ImportEntry,
        resolved_paths: &[std::path::PathBuf],
        alternatives: bool,
        allowed_files: Option<&BTreeSet<(&str, &str)>>,
    ) {
        let files = resolved_paths
            .iter()
            .filter_map(|resolved| {
                let (target, root) = packages
                    .iter()
                    .filter(|(_, root, _)| resolved.starts_with(root))
                    .max_by_key(|(_, root, _)| root.components().count())
                    .map(|(target, root, _)| (*target, *root))?;
                let inner = resolved.strip_prefix(root).ok()?;
                if target == name {
                    return None;
                }
                let inner = inner
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                if let Some(allowed) = allowed_files
                    && !allowed.contains(&(target, inner.as_str()))
                {
                    return None;
                }
                Some((target.to_string(), inner))
            })
            .collect::<BTreeSet<_>>();
        if files.is_empty() && !alternatives {
            return;
        }
        tree.links.insert(
            (
                name.to_string(),
                import.file.clone(),
                import.specifier.clone(),
                import.syntax,
            ),
            Link {
                files,
                alternatives,
            },
        );
    }
}

/// The answers of a stitched program. Nodes are named `<package>\0<text>`
/// and numbered by their position in `nodes`, which is sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stitched {
    pub(crate) nodes: Vec<String>,
    pub(crate) sites: Vec<SiteEntry>,
    /// The imports the stitch did not link, with the reason.
    pub(crate) open_imports: Vec<OpenImport>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct OpenImport {
    pub(crate) package: String,
    pub(crate) file: String,
    pub(crate) specifier: String,
    pub(crate) reason: &'static str,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum StitchError {
    #[error("the solve of package `{package}` was cut short by its budget: {events:?}")]
    BudgetExceeded {
        package: String,
        events: Vec<String>,
    },
    #[error("the stitched union solve was cut short by its budget: {events:?}")]
    UnionBudgetExceeded { events: Vec<String> },
    #[error("two package graphs are named `{0}`")]
    DuplicatePackage(String),
    #[error("package `{package}` has an invalid boundary: {reason}")]
    InvalidBoundary { package: String, reason: String },
}

#[derive(Default)]
pub(crate) struct ProjectedSignatureNodes {
    pub(crate) params: BTreeMap<usize, SemanticNodeId>,
    pub(crate) rest: Option<SemanticNodeId>,
    pub(crate) this: Option<SemanticNodeId>,
    pub(crate) ret: Option<SemanticNodeId>,
}

/// A library call the call graph does not show, by the path of its file, with the function
/// of the program it runs, if it runs one.
#[derive(Debug, Clone)]
pub(crate) struct NamedLibraryCall {
    pub(crate) file: String,
    pub(crate) span: FlowSpan,
    pub(crate) name: String,
    pub(crate) run: Option<SemanticNodeId>,
}

/// Shared pre-solve output of stitching package graphs: projected nodes and
/// their explicit semantic roles, per-package local-to-projected maps,
/// projected constraints, updated function signatures, and open imports.
///
/// Consumed both by the portable [`stitch_with_budget_and_timings`] parity
/// solver and directly by `polint.semantic_graph` so production checks
/// normalize and solve the combined graph once on the real DB interner.
pub(crate) struct ProjectedStitch {
    pub(crate) nodes: Vec<Arc<str>>,
    pub(crate) node_roles: Vec<NodeRole>,
    pub(crate) global: Vec<Vec<SemanticNodeId>>,
    pub(crate) constraints: Vec<ConstraintEntry>,
    pub(crate) signatures: BTreeMap<SemanticNodeId, ProjectedSignatureNodes>,
    pub(crate) open_imports: Vec<OpenImport>,
    /// The library calls only the data flow reads.
    pub(crate) library_calls: Vec<NamedLibraryCall>,
    pub(crate) restore_ms: u128,
    pub(crate) project_ms: u128,
}

struct StitchProjectionHost {
    nodes: Vec<Arc<str>>,
    node_roles: Vec<NodeRole>,
    node_index: HashMap<Arc<str>, SemanticNodeId>,
    constraints: Vec<ConstraintEntry>,
    signatures: BTreeMap<SemanticNodeId, ProjectedSignatureNodes>,
    scratch: String,
    local_scratch: String,
    follows_packages: bool,
    /// By the index of the file.
    library_calls: Vec<(usize, FlowSpan, String, Option<SemanticNodeId>)>,
}

impl StitchProjectionHost {
    fn intern_qualified_identity(
        &mut self,
        owner: &str,
        node_kind: &str,
        role: NodeRole,
        identity: &str,
    ) -> SemanticNodeId {
        write_node_key_from_identity(&mut self.local_scratch, node_kind, identity);
        self.scratch.clear();
        self.scratch
            .reserve(owner.len() + 1 + self.local_scratch.len());
        self.scratch.push_str(owner);
        self.scratch.push('\0');
        self.scratch.push_str(&self.local_scratch);
        if let Some(&id) = self.node_index.get(self.scratch.as_str()) {
            return id;
        }
        let id = SemanticNodeId(self.nodes.len() as u64);
        let qualified: Arc<str> = Arc::from(self.scratch.as_str());
        self.nodes.push(Arc::clone(&qualified));
        self.node_roles.push(role);
        self.node_index.insert(qualified, id);
        id
    }
}

impl ValueFlowProjectionHost for StitchProjectionHost {
    fn base_constraint_len(&self) -> usize {
        self.constraints.len()
    }

    fn base_constraint_kind(&self, at: usize) -> &ConstraintKind {
        &self.constraints[at].kind
    }

    fn base_constraint_key(&self, at: usize) -> String {
        self.constraints[at].key.clone()
    }

    fn needs_constraint_owners(&self) -> bool {
        true
    }

    fn flow_names(&self) -> bool {
        self.follows_packages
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
        let run = run.map(|function| function.node);
        self.library_calls.push((file, span, name.to_string(), run));
    }

    fn intern_value_flow_place(&mut self, owner: &str, identity: &str) -> SemanticNodeId {
        self.intern_qualified_identity(owner, "value_flow", NodeRole::Place, identity)
    }

    fn intern_function_param(
        &mut self,
        owner: &str,
        function: &FunctionHandle,
        position: u8,
    ) -> SemanticNodeId {
        let node = self.intern_qualified_identity(
            owner,
            "function_param",
            NodeRole::FunctionParam,
            &format!("{}#{position}", function.key),
        );
        self.signatures
            .entry(function.node)
            .or_default()
            .params
            .insert(usize::from(position), node);
        node
    }

    fn intern_function_rest(&mut self, owner: &str, function: &FunctionHandle) -> SemanticNodeId {
        let node = self.intern_qualified_identity(
            owner,
            "function_rest",
            NodeRole::FunctionRest,
            &function.key,
        );
        self.signatures.entry(function.node).or_default().rest = Some(node);
        node
    }

    fn apply_projection_changes(
        &mut self,
        added: Vec<(usize, SemanticNodeId, String)>,
        moved: Vec<(usize, SemanticNodeId, String)>,
        named: &HashSet<SemanticNodeId>,
        returns: &HashSet<SemanticNodeId>,
        pending: Vec<(ConstraintKind, String)>,
        pending_owners: Vec<&str>,
    ) {
        let mut places = BTreeMap::new();
        let mut place_of = |host: &mut Self, site: SemanticNodeId| {
            *places.entry(site).or_insert_with(|| {
                let qualified = Arc::clone(&host.nodes[site.0 as usize]);
                let (owner, local) = qualified
                    .split_once('\0')
                    .expect("stitched node text is `<package>\\0<local>`");
                host.intern_value_flow_place(owner, &format!("shared#{local}"))
            })
        };
        let mut extra = Vec::with_capacity(added.len() + moved.len());
        for (at, site, key) in added {
            let place = place_of(self, site);
            let mut entry = self.constraints[at].clone();
            match &mut entry.kind {
                ConstraintKind::CopyEdge { dst, .. }
                | ConstraintKind::Alloc { dst, .. }
                | ConstraintKind::FieldLoad { dst, .. } => *dst = place,
                _ => continue,
            }
            entry.key = format!("{key}#shared");
            extra.push(entry);
        }
        for (at, site, key) in moved {
            let place = place_of(self, site);
            let entry = &mut self.constraints[at];
            let ConstraintKind::CallConstraint {
                callsite, callee, ..
            } = &mut entry.kind
            else {
                continue;
            };
            *callsite = place;
            if let Some(callee) = *callee {
                extra.push(ConstraintEntry {
                    kind: ConstraintKind::CallConstraint {
                        callsite: site,
                        callee: Some(callee),
                        receiver: None,
                        arguments: Vec::new(),
                        spread_from: None,
                        result: None,
                    },
                    key: format!("{key}#site"),
                    ..entry.clone()
                });
            }
        }
        self.constraints.extend(extra);
        self.constraints.retain(|entry| {
            should_retain_base_constraint(&entry.kind, entry.precision, named, returns)
        });
        debug_assert_eq!(pending.len(), pending_owners.len());
        let pending_entries: Vec<ConstraintEntry> = pending
            .into_par_iter()
            .zip(pending_owners.into_par_iter())
            .map(|((kind, local_identity), owner)| {
                let mut key_buf = String::new();
                write_constraint_key(&mut key_buf, &kind, &local_identity, None);
                ConstraintEntry {
                    kind,
                    status: PointsToStatus::Present,
                    precision: PointsToPrecision::FlowInsensitive,
                    key: node_text(owner, &key_buf),
                }
            })
            .collect();
        self.constraints.extend(pending_entries);
    }
}

/// Stage timings of a [`stitch`] call, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StitchTimings {
    pub(crate) restore_ms: u128,
    pub(crate) project_ms: u128,
    pub(crate) sort_remap_ms: u128,
    pub(crate) solve_ms: u128,
    pub(crate) total_ms: u128,
}

/// Stitches `graphs`, each named by its package, along the links of `tree`.
/// The answer does not depend on the order of `graphs`.
pub(crate) fn stitch(
    graphs: &[(&str, &TsPackageGraph)],
    tree: &Tree,
) -> Result<Stitched, StitchError> {
    stitch_with_timings(graphs, tree).map(|(stitched, _)| stitched)
}

/// Like [`stitch`], also returning per-stage timings.
pub(crate) fn stitch_with_timings(
    graphs: &[(&str, &TsPackageGraph)],
    tree: &Tree,
) -> Result<(Stitched, StitchTimings), StitchError> {
    stitch_with_budget_and_timings(graphs, tree, &SolverBudget::default())
}

pub(crate) type NamedTsGraph<'a> = (&'a str, &'a TsPackageGraph);

/// Runs the checked restoration and shared value-flow projection across
/// `graphs` (sorted by package name inside) along `tree`, returning the
/// projected nodes, roles, local-to-projected maps, constraints, signatures,
/// and open imports before any final sort/intern/solve tail.
pub(crate) fn project_stitched_graphs<'a>(
    graphs: &[NamedTsGraph<'a>],
    tree: &Tree,
    follows_packages: bool,
) -> Result<(Vec<NamedTsGraph<'a>>, ProjectedStitch), StitchError> {
    let mut graphs = graphs.to_vec();
    graphs.sort_by_key(|(name, _)| *name);
    if let Some(pair) = graphs.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(StitchError::DuplicatePackage(pair[0].0.to_string()));
    }
    if let Some((name, graph)) = graphs.iter().find(|(_, graph)| {
        graph.budget.status != PointsToBudgetStatus::WithinBudget || !graph.budget.events.is_empty()
    }) {
        return Err(StitchError::BudgetExceeded {
            package: (*name).to_string(),
            events: graph.budget.events.clone(),
        });
    }

    let t0 = std::time::Instant::now();
    let total_nodes: usize = graphs.iter().map(|(_, graph)| graph.nodes.len()).sum();
    let mut initial_texts: Vec<Arc<str>> = Vec::with_capacity(total_nodes);
    let mut initial_roles: Vec<NodeRole> = Vec::with_capacity(total_nodes);
    let mut node_index = HashMap::with_capacity(total_nodes);
    let mut global = Vec::with_capacity(graphs.len());
    let mut scratch = String::new();
    for (name, graph) in &graphs {
        if graph.node_roles.len() != graph.nodes.len() {
            return Err(StitchError::InvalidBoundary {
                package: (*name).to_string(),
                reason: format!(
                    "node_roles length {} does not match nodes length {}",
                    graph.node_roles.len(),
                    graph.nodes.len()
                ),
            });
        }
        let mut map = Vec::with_capacity(graph.nodes.len());
        for (text, &role) in graph.nodes.iter().zip(&graph.node_roles) {
            scratch.clear();
            scratch.reserve(name.len() + 1 + text.len());
            scratch.push_str(name);
            scratch.push('\0');
            scratch.push_str(text);
            let id = if let Some(&existing) = node_index.get(scratch.as_str()) {
                existing
            } else {
                let id = SemanticNodeId(initial_texts.len() as u64);
                let qualified: Arc<str> = Arc::from(scratch.as_str());
                initial_texts.push(Arc::clone(&qualified));
                initial_roles.push(role);
                node_index.insert(qualified, id);
                id
            };
            map.push(id);
        }
        global.push(map);
    }
    let by_name = graphs
        .iter()
        .enumerate()
        .map(|(at, (name, _))| (*name, at))
        .collect::<BTreeMap<_, _>>();

    // Report open imports just as before.
    let mut open_imports = Vec::new();
    for (name, graph) in &graphs {
        for import in &graph.boundary.imports {
            let open = |reason| OpenImport {
                package: (*name).to_string(),
                file: import.file.clone(),
                specifier: import.specifier.clone(),
                reason,
            };
            let key = (
                (*name).to_string(),
                import.file.clone(),
                import.specifier.clone(),
                import.syntax,
            );
            let Some(link) = tree.links.get(&key) else {
                open_imports.push(open("unlinked_import"));
                continue;
            };
            if link.alternatives {
                open_imports.push(open("no_single_target"));
            }
            for (target, file) in &link.files {
                if let Err(reason) = link_source(&graphs, &by_name, target, file, import.value) {
                    open_imports.push(open(reason));
                }
            }
        }
    }

    // Restore pre-projection base constraints and signatures from every graph.
    let total_base: usize = graphs
        .iter()
        .map(|(_, g)| {
            g.boundary.language.base.surviving.len() + g.boundary.language.base.displaced.len()
        })
        .sum();
    let mut base_constraints = Vec::with_capacity(total_base);
    let mut signatures = BTreeMap::<SemanticNodeId, ProjectedSignatureNodes>::new();
    for (at, (name, graph)) in graphs.iter().enumerate() {
        let node = |number: u32| -> Result<SemanticNodeId, StitchError> {
            global[at]
                .get(number as usize)
                .copied()
                .ok_or_else(|| StitchError::InvalidBoundary {
                    package: (*name).to_string(),
                    reason: format!("node index {number} out of bounds"),
                })
        };
        let base = &graph.boundary.language.base;
        let mut prev_idx: Option<u32> = None;
        for &idx in &base.surviving {
            if prev_idx.is_some_and(|prev| idx <= prev) {
                return Err(StitchError::InvalidBoundary {
                    package: (*name).to_string(),
                    reason: format!("surviving base constraint index {idx} is not strictly sorted"),
                });
            }
            prev_idx = Some(idx);
            let mut entry = graph
                .constraints
                .get(idx as usize)
                .ok_or_else(|| StitchError::InvalidBoundary {
                    package: (*name).to_string(),
                    reason: format!(
                        "surviving base constraint index {idx} out of bounds ({})",
                        graph.constraints.len()
                    ),
                })?
                .clone();
            let mut failed = None;
            entry
                .kind
                .remap_nodes(|id| match ConstraintEntry::try_node(id) {
                    Some(number) => match node(number) {
                        Ok(mapped) => mapped,
                        Err(error) => {
                            if failed.is_none() {
                                failed = Some(error);
                            }
                            id
                        }
                    },
                    None => {
                        if failed.is_none() {
                            failed = Some(StitchError::InvalidBoundary {
                                package: (*name).to_string(),
                                reason: format!("constraint node id {} exceeds u32", id.0),
                            });
                        }
                        id
                    }
                });
            if let Some(error) = failed {
                return Err(error);
            }
            entry.key = node_text(name, &entry.key);
            base_constraints.push(entry);
        }
        for displaced in &base.displaced {
            let mut entry = displaced.clone();
            let mut failed = None;
            entry
                .kind
                .remap_nodes(|id| match ConstraintEntry::try_node(id) {
                    Some(number) => match node(number) {
                        Ok(mapped) => mapped,
                        Err(error) => {
                            if failed.is_none() {
                                failed = Some(error);
                            }
                            id
                        }
                    },
                    None => {
                        if failed.is_none() {
                            failed = Some(StitchError::InvalidBoundary {
                                package: (*name).to_string(),
                                reason: format!("constraint node id {} exceeds u32", id.0),
                            });
                        }
                        id
                    }
                });
            if let Some(error) = failed {
                return Err(error);
            }
            entry.key = node_text(name, &entry.key);
            base_constraints.push(entry);
        }
        for signature in &graph.signatures {
            let fn_node = node(signature.function)?;
            let sig = signatures.entry(fn_node).or_default();
            for &(position, param) in &signature.params {
                sig.params.insert(position, node(param)?);
            }
            if let Some(rest) = signature.rest {
                sig.rest = Some(node(rest)?);
            }
            if let Some(this) = signature.this {
                sig.this = Some(node(this)?);
            }
            if let Some(ret) = signature.ret {
                sig.ret = Some(node(ret)?);
            }
        }
    }

    // Order every package file identically to whole-program relative path order.
    let mut ordered_files = Vec::new();
    for (pkg_idx, (name, graph)) in graphs.iter().enumerate() {
        for (file_idx, file) in graph.boundary.language.files.iter().enumerate() {
            let whole_path = if *name == "." {
                file.path.clone()
            } else {
                format!("{name}/{}", file.path)
            };
            ordered_files.push((whole_path, pkg_idx, file_idx));
        }
    }
    ordered_files.sort_by(|left, right| left.0.cmp(&right.0));
    let mut joined_index = BTreeMap::<(&str, &str), usize>::new();
    for (joined, &(_, pkg_idx, file_idx)) in ordered_files.iter().enumerate() {
        let (pkg_name, graph) = graphs[pkg_idx];
        let file = &graph.boundary.language.files[file_idx];
        joined_index.insert((pkg_name, file.path.as_str()), joined);
    }

    let is_lowered = |joined: usize| {
        let (_, pkg_idx, file_idx) = &ordered_files[joined];
        graphs[*pkg_idx].1.boundary.language.files[*file_idx]
            .flows
            .lowered
    };

    let link_lookup = tree
        .links
        .iter()
        .map(|((pkg, file, spec, syntax), link)| {
            ((pkg.as_str(), file.as_str(), spec.as_str(), *syntax), link)
        })
        .collect::<HashMap<_, _>>();

    let mut file_inputs = Vec::with_capacity(ordered_files.len());
    for &(_, pkg_idx, file_idx) in &ordered_files {
        let (pkg_name, graph) = graphs[pkg_idx];
        let file = &graph.boundary.language.files[file_idx];
        if file.requests.len() != file.flows.requests.len() {
            return Err(StitchError::InvalidBoundary {
                package: pkg_name.to_string(),
                reason: format!(
                    "file `{}` has {} request resolutions for {} flow requests",
                    file.path,
                    file.requests.len(),
                    file.flows.requests.len()
                ),
            });
        }
        let node = |number: u32| -> Result<SemanticNodeId, StitchError> {
            global[pkg_idx]
                .get(number as usize)
                .copied()
                .ok_or_else(|| StitchError::InvalidBoundary {
                    package: pkg_name.to_string(),
                    reason: format!("node index {number} out of bounds in `{}`", file.path),
                })
        };
        let mut req_targets = Vec::with_capacity(file.flows.requests.len());
        let mut req_links = Vec::with_capacity(file.flows.requests.len());
        for (req_idx, flow_req) in file.flows.requests.iter().enumerate() {
            match &file.requests[req_idx] {
                TsRequestResolution::Local(local_target) => {
                    let target = joined_index
                        .get(&(pkg_name, local_target.as_str()))
                        .copied();
                    req_targets.push(target);
                    req_links.push(Vec::new());
                }
                TsRequestResolution::Open { alternatives } => {
                    req_targets.push(None);
                    let mut linked = BTreeSet::new();
                    for alt in alternatives {
                        if let Some(&target) = joined_index.get(&(pkg_name, alt.as_str()))
                            && is_lowered(target)
                        {
                            linked.insert(target);
                        }
                    }
                    if let Some(link) = link_lookup.get(&(
                        pkg_name,
                        file.path.as_str(),
                        flow_req.specifier.as_ref(),
                        flow_req.syntax,
                    )) {
                        for (target_pkg, target_file) in &link.files {
                            if let Some(&target) =
                                joined_index.get(&(target_pkg.as_str(), target_file.as_str()))
                                && is_lowered(target)
                            {
                                linked.insert(target);
                            }
                        }
                    }
                    req_links.push(linked.into_iter().collect());
                }
            }
        }
        let mut functions = BTreeMap::<_, Vec<FunctionHandle>>::new();
        for f in &file.functions {
            let fn_node = node(f.node)?;
            let fn_text =
                graph
                    .nodes
                    .get(f.node as usize)
                    .ok_or_else(|| StitchError::InvalidBoundary {
                        package: pkg_name.to_string(),
                        reason: format!(
                            "function node index {} out of bounds in `{}`",
                            f.node, file.path
                        ),
                    })?;
            let fn_key = Arc::<str>::from(fn_text.as_str());
            functions.entry(f.span).or_default().push(FunctionHandle {
                node: fn_node,
                this: node(f.this)?,
                ret: node(f.ret)?,
                key: fn_key,
                function_id: None,
            });
        }
        let mut callsites = BTreeMap::<_, Vec<SemanticNodeId>>::new();
        let mut all_sites = Vec::with_capacity(file.callsites.len());
        for site in &file.callsites {
            let site_node = node(site.node)?;
            callsites.entry(site.span).or_default().push(site_node);
            all_sites.push((
                site.span,
                site_node,
                Arc::<str>::from(site.site_key.as_str()),
            ));
        }
        file_inputs.push(ValueFlowFileInput {
            owner: pkg_name,
            path: file.path.as_str(),
            flows: &file.flows,
            requests: req_targets,
            links: req_links,
            functions,
            callsites,
            all_sites,
        });
    }

    let t_restore = t0.elapsed().as_millis();
    let mut host = StitchProjectionHost {
        nodes: initial_texts,
        node_roles: initial_roles,
        node_index,
        constraints: base_constraints,
        signatures,
        scratch,
        local_scratch: String::new(),
        follows_packages,
        library_calls: Vec::new(),
    };
    project_value_flows_shared(&mut host, file_inputs);
    let t_project = t0.elapsed().as_millis().saturating_sub(t_restore);
    open_imports.sort();
    open_imports.dedup();
    Ok((
        graphs,
        ProjectedStitch {
            nodes: host.nodes,
            node_roles: host.node_roles,
            global,
            constraints: host.constraints,
            signatures: host.signatures,
            open_imports,
            library_calls: host
                .library_calls
                .into_iter()
                .map(|(file, span, name, run)| NamedLibraryCall {
                    file: ordered_files[file].0.clone(),
                    span,
                    name,
                    run,
                })
                .collect(),
            restore_ms: t_restore,
            project_ms: t_project,
        },
    ))
}

/// Like [`stitch_with_timings`], using an explicit [`SolverBudget`] for the union solve.
pub(crate) fn stitch_with_budget_and_timings(
    graphs: &[(&str, &TsPackageGraph)],
    tree: &Tree,
    budget: &SolverBudget,
) -> Result<(Stitched, StitchTimings), StitchError> {
    let t0 = std::time::Instant::now();
    let (graphs, projected) = project_stitched_graphs(graphs, tree, false)?;
    let t_restore = projected.restore_ms;
    let t_project = projected.project_ms;
    let mut constraints_entries = projected.constraints;
    let nodes = projected.nodes;
    let global = projected.global;
    let signatures = projected.signatures;
    let open_imports = projected.open_imports;

    // Sort all final qualified node texts and remap every node reference so the
    // stitched result is completely independent of input graph order.
    let mut order = (0..nodes.len()).collect::<Vec<_>>();
    order.par_sort_unstable_by(|&a, &b| nodes[a].cmp(&nodes[b]));
    let mut remap = vec![SemanticNodeId(0); nodes.len()];
    let mut final_texts = Vec::with_capacity(nodes.len());
    for (new_idx, old_idx) in order.into_iter().enumerate() {
        remap[old_idx] = SemanticNodeId(new_idx as u64);
        final_texts.push(nodes[old_idx].to_string());
    }
    let remap_node = |id: SemanticNodeId| remap[id.0 as usize];

    constraints_entries
        .par_iter_mut()
        .for_each(|entry| entry.kind.remap_nodes(remap_node));
    // Single unstable sort matching `SemanticGraphOutput::normalized` stable-key
    // order while keeping identical rows adjacent for deduplication.
    constraints_entries.par_sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.cmp(b)));
    constraints_entries.dedup();
    let t_sort_remap = t0
        .elapsed()
        .as_millis()
        .saturating_sub(t_restore + t_project);

    let interner = StableKeyInterner::default();
    let node_keys = interner.intern_batch(&final_texts);
    let key_of = |node: SemanticNodeId| node_keys[node.0 as usize];
    let constraint_keys: Vec<&str> = constraints_entries
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    let interned_constraint_keys = interner.intern_batch(&constraint_keys);
    let constraints = constraints_entries
        .into_iter()
        .zip(interned_constraint_keys)
        .enumerate()
        .map(|(at, (entry, stable_key))| ConstraintFact {
            id: SemanticConstraintId(at as u64),
            kind: entry.kind,
            status: entry.status,
            precision: entry.precision,
            stable_key,
        })
        .collect::<Vec<_>>();

    let by_callsite = callsite_constraint_info(&constraints);
    let mut inputs = TsPointsToInputs {
        invocations: invocations(&constraints),
        outside_read_only: read_only_objects(&constraints),
        constraints,
        ..TsPointsToInputs::default()
    };
    for (at, (name, graph)) in graphs.iter().enumerate() {
        let node = |number: u32, label: &str| -> Result<SemanticNodeId, StitchError> {
            global[at]
                .get(number as usize)
                .copied()
                .map(remap_node)
                .ok_or_else(|| StitchError::InvalidBoundary {
                    package: (*name).to_string(),
                    reason: format!("{label} node index {number} out of bounds"),
                })
        };
        for function in &graph.functions {
            let function = node(function.node, "function")?;
            inputs
                .callable_objects
                .insert(object_for_node(function), (function, key_of(function)));
        }
        for site in &graph.callsites {
            let callsite = node(site.node, "callsite")?;
            let caller = node(site.caller, "callsite caller")?;
            let (constraint_stable_key, precision) =
                by_callsite.get(&callsite).copied().unwrap_or_else(|| {
                    (
                        interner.intern(node_text(name, &site.constraint)),
                        PointsToPrecision::FlowInsensitive,
                    )
                });
            inputs.callsites.push(TsPointsToCallsite {
                caller_node: caller,
                callsite_node: callsite,
                callsite_stable_key: key_of(callsite),
                constraint_stable_key,
                precision,
            });
        }
    }
    for (fn_node, sig) in signatures {
        let fn_node = remap_node(fn_node);
        let place = |id: SemanticNodeId| {
            let mapped = remap_node(id);
            SignaturePlace {
                var: var_for_node(mapped),
                stable_key: key_of(mapped),
            }
        };
        inputs.signatures.insert(
            object_for_node(fn_node),
            PointsToSignature {
                params: sig
                    .params
                    .into_iter()
                    .map(|(position, id)| (position, place(id)))
                    .collect(),
                rest: sig.rest.map(place),
                this: sig.this.map(place),
                ret: sig.ret.map(place),
            },
        );
    }
    inputs.add_copies(|node| Some(key_of(node)));
    inputs.callsites.sort_by_key(|site| site.callsite_node);

    let t_before_solve = t0.elapsed().as_millis();
    let result = solve_ts_call_sites(&interner, &inputs, budget);
    if result.points_to.budget_status != PointsToBudgetStatus::WithinBudget
        || !result.points_to.budget_reasons.is_empty()
    {
        return Err(StitchError::UnionBudgetExceeded {
            events: result.points_to.budget_reasons.into_iter().collect(),
        });
    }
    let number = |node: SemanticNodeId| u32::try_from(node.0).expect("node count fits u32");
    let sites = site_answers(&inputs, &result)
        .into_iter()
        .map(|answer| SiteEntry {
            callsite: number(answer.callsite),
            status: answer.status,
            claim: answer.claim,
            targets: answer
                .targets
                .iter()
                .map(|target| number(*target))
                .collect(),
        })
        .collect();
    let t_total = t0.elapsed().as_millis();
    let t_solve = t_total.saturating_sub(t_before_solve);
    Ok((
        Stitched {
            nodes: final_texts,
            sites,
            open_imports,
        },
        StitchTimings {
            restore_ms: t_restore,
            project_ms: t_project,
            sort_remap_ms: t_sort_remap,
            solve_ms: t_solve,
            total_ms: t_total,
        },
    ))
}

fn node_text(package: &str, text: &str) -> String {
    format!("{package}\0{text}")
}

/// Checks whether the target package graph exists for an import link.
fn link_source(
    graphs: &[(&str, &TsPackageGraph)],
    by_name: &BTreeMap<&str, usize>,
    target: &str,
    file: &str,
    value: ModuleValue,
) -> Result<Option<u32>, &'static str> {
    let Some(&at) = by_name.get(target) else {
        return Err("missing_package_graph");
    };
    let modules = &graphs[at].1.boundary.modules;
    let Ok(found) = modules.binary_search_by(|entry| entry.file.as_str().cmp(file)) else {
        return Ok(None);
    };
    let place = match value {
        ModuleValue::Module => modules[found].module,
        ModuleValue::Namespace => modules[found].namespace,
    };
    Ok(place)
}
