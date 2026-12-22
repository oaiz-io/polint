//! Exports the TS/JS points-to inputs of one package, with the answers of
//! their solve, as a package graph.
//!
//! The package is analysed with its own directory as the root, so the paths
//! and node texts in the graph are relative to the package.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use foldhash::HashMap;
use serde::{Deserialize, Serialize};

use super::{TsPointsToInputs, site_answers, solve_ts_call_sites};
use crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME;
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::ids::SemanticNodeId;
use crate::analysis_neutral::package_graph::{
    Boundary, BudgetEntry, CallsiteEntry, ConstraintEntry, EntryConfig, FileCallsiteSpec,
    FileFunctionSpec, FunctionEntry, ImportEntry, ModuleEntry, ModuleValue, NodeRole, PackageGraph,
    PackageIdentity, SignatureEntry, SiteEntry, compute_file_callsite_identities,
    compute_file_function_identities,
};
use crate::analysis_neutral::semantic_graph::build::node_key_from_identity;
use crate::analysis_neutral::semantic_graph::constraints::{ConstraintFact, ConstraintKind};
use crate::analysis_neutral::semantic_graph::facts::NodeKind;
use crate::analysis_neutral::solver::budget::SolverBudget;
use crate::internal_core::StableKeyInterner;
use crate::ts::constraints::{FlowSpan, TsValueFlows};
use crate::ts::semantic_graph_build::{TsRequestResolution, TsValueFlowProjectionCapture};

/// A TS/JS package graph carrying the pre-projection value-flow inputs needed
/// to replay cross-package description and projection during stitching.
pub(crate) type TsPackageGraph = PackageGraph<TsBoundary>;

/// Language-specific boundary payload for a TS/JS package graph.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TsBoundary {
    /// Reversible pre-projection base constraints so stitching can replay the
    /// shared value-flow projection without stale standalone decisions.
    pub(crate) base: TsBaseConstraints,
    /// Per-file pre-copy value flows and local node/request mappings, in file order.
    pub(crate) files: Vec<TsFileBoundary>,
}

/// Compact reversible representation of the pre-projection base constraints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TsBaseConstraints {
    /// Sorted indices into [`PackageGraph::constraints`] of base constraints
    /// that survived standalone value-flow projection unchanged.
    pub(crate) surviving: Vec<u32>,
    /// Base constraints that standalone value-flow projection mutated or
    /// removed, stored in canonical [`ConstraintEntry`] form.
    pub(crate) displaced: Vec<ConstraintEntry>,
}

/// Pre-projection function span mapping for one file, using graph node numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TsFileFunctionEntry {
    pub(crate) span: FlowSpan,
    pub(crate) node: u32,
    pub(crate) this: u32,
    pub(crate) ret: u32,
}

/// Pre-projection call site span mapping for one file, using graph node numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TsFileCallsiteEntry {
    pub(crate) span: FlowSpan,
    pub(crate) node: u32,
    pub(crate) site_key: String,
}

/// Pre-projection value-flow inputs for one TS/JS file in a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TsFileBoundary {
    pub(crate) path: String,
    pub(crate) flows: TsValueFlows,
    pub(crate) requests: Vec<TsRequestResolution>,
    pub(crate) functions: Vec<TsFileFunctionEntry>,
    pub(crate) callsites: Vec<TsFileCallsiteEntry>,
}

/// Restores the canonical pre-projection base constraint set of `graph`.
#[cfg(test)]
pub(crate) fn restore_base_constraints(
    graph: &TsPackageGraph,
) -> Result<Vec<ConstraintEntry>, String> {
    let base = &graph.boundary.language.base;
    let mut restored = Vec::with_capacity(base.surviving.len() + base.displaced.len());
    for &index in &base.surviving {
        let entry = graph.constraints.get(index as usize).ok_or_else(|| {
            format!(
                "surviving base constraint index {index} exceeds constraint table length {}",
                graph.constraints.len()
            )
        })?;
        restored.push(entry.clone());
    }
    restored.extend(base.displaced.iter().cloned());
    restored.sort();
    restored.dedup();
    Ok(restored)
}

/// The package graph of the package analysed into `db`, rooted at `root`.
/// `capture` carries the pre-projection value flows and base constraints
/// captured during the package's semantic-graph build. `integrity` is the
/// registry integrity value of the package tarball, when the caller knows it.
pub(crate) fn export(
    db: &impl AnalysisHost,
    capture: TsValueFlowProjectionCapture,
    root: &Path,
    integrity: Option<&str>,
) -> anyhow::Result<TsPackageGraph> {
    let entry = EntryConfig::read(root, crate::ts::module_graph::EXPORT_CONDITIONS);
    export_with_entry(db, capture, root, integrity, entry)
}

/// Like [`export`], using an explicit [`EntryConfig`] chosen before traversal.
///
/// For partial entry-driven selections, pass `integrity: None` so the identity
/// hashes the selected source files rather than a whole-tarball integrity.
pub(crate) fn export_with_entry(
    db: &impl AnalysisHost,
    capture: TsValueFlowProjectionCapture,
    root: &Path,
    integrity: Option<&str>,
    entry: EntryConfig,
) -> anyhow::Result<TsPackageGraph> {
    use sha2::{Digest as _, Sha256};
    let file_hashes: Vec<(String, String)> = db
        .files()
        .iter()
        .map(|file| {
            let digest = Sha256::digest(file.source.as_bytes());
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            (file.relative_path.clone(), hex)
        })
        .collect();
    let identity = PackageIdentity::read_with_entry(
        root,
        file_hashes
            .iter()
            .map(|(path, sha)| (path.as_str(), sha.as_str())),
        integrity,
        entry,
        &crate::analysis_neutral::adaptation::platform::digest_evidence(),
    );
    export_with_identity(db, capture, identity, &SolverBudget::default())
}

/// Like [`export_with_entry`], using a canonical pre-computed [`PackageIdentity`]
/// and explicit [`SolverBudget`] so stored graphs carry the exact identity that
/// derived their cache key.
pub(crate) fn export_with_identity(
    db: &impl AnalysisHost,
    capture: TsValueFlowProjectionCapture,
    identity: PackageIdentity,
    budget: &SolverBudget,
) -> anyhow::Result<TsPackageGraph> {
    let interner = db.stable_key_interner();
    let inputs = TsPointsToInputs::from_db(db);
    let result = solve_ts_call_sites(&interner, &inputs, budget);

    let db_node_by_key: HashMap<_, _> = db
        .semantic_nodes()
        .iter()
        .map(|node| (node.stable_key, node.id))
        .collect();
    let resolve_captured = |node: SemanticNodeId| -> anyhow::Result<SemanticNodeId> {
        let key = capture
            .node_keys
            .get(node.0 as usize)
            .ok_or_else(|| anyhow::anyhow!("captured node {node:?} out of bounds"))?;
        db_node_by_key
            .get(key)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("captured node key {:?} missing from semantic DB", key))
    };
    let surviving_base = capture
        .surviving_base
        .into_iter()
        .filter(|constraint| !matches!(constraint.kind, ConstraintKind::TypeConstraint { .. }))
        .map(|mut constraint| -> anyhow::Result<ConstraintFact> {
            let mut failed = None;
            constraint
                .kind
                .remap_nodes(|node| match resolve_captured(node) {
                    Ok(mapped) => mapped,
                    Err(error) => {
                        if failed.is_none() {
                            failed = Some(error);
                        }
                        node
                    }
                });
            if let Some(error) = failed {
                return Err(error);
            }
            Ok(constraint)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let displaced_base = capture
        .displaced_base
        .into_iter()
        .filter(|constraint| !matches!(constraint.kind, ConstraintKind::TypeConstraint { .. }))
        .map(|mut constraint| -> anyhow::Result<ConstraintFact> {
            let mut failed = None;
            constraint
                .kind
                .remap_nodes(|node| match resolve_captured(node) {
                    Ok(mapped) => mapped,
                    Err(error) => {
                        if failed.is_none() {
                            failed = Some(error);
                        }
                        node
                    }
                });
            if let Some(error) = failed {
                return Err(error);
            }
            Ok(constraint)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    struct ResolvedFileNodes {
        path: String,
        flows: TsValueFlows,
        requests: Vec<TsRequestResolution>,
        functions: Vec<(FlowSpan, SemanticNodeId, SemanticNodeId, SemanticNodeId)>,
        callsites: Vec<(FlowSpan, SemanticNodeId, String)>,
    }
    let resolved_files = capture
        .files
        .into_iter()
        .map(|file| -> anyhow::Result<ResolvedFileNodes> {
            let functions = file
                .functions
                .into_iter()
                .map(|function| {
                    Ok((
                        function.span,
                        resolve_captured(function.node)?,
                        resolve_captured(function.this)?,
                        resolve_captured(function.ret)?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let callsites = file
                .callsites
                .into_iter()
                .map(|site| Ok((site.span, resolve_captured(site.node)?, site.site_key)))
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok(ResolvedFileNodes {
                path: file.path,
                flows: file.flows,
                requests: file.requests,
                functions,
                callsites,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    // A type constraint names a type fact by its run-local id, and the solve
    // does not read it, so the graph leaves it out.
    let constraints = inputs
        .constraints
        .iter()
        .filter(|constraint| !matches!(constraint.kind, ConstraintKind::TypeConstraint { .. }))
        .collect::<Vec<_>>();
    let signatures = signature_places(db);

    let mut referenced = BTreeSet::new();
    referenced.extend(constraints.iter().flat_map(|c| c.kind.referenced_nodes()));
    referenced.extend(
        surviving_base
            .iter()
            .flat_map(|c| c.kind.referenced_nodes()),
    );
    referenced.extend(
        displaced_base
            .iter()
            .flat_map(|c| c.kind.referenced_nodes()),
    );
    referenced.extend(inputs.callable_objects.values().map(|(node, _)| *node));
    referenced.extend(
        inputs
            .callsites
            .iter()
            .flat_map(|site| [site.callsite_node, site.caller_node]),
    );
    referenced.extend(signatures.values().flatten().map(|(_, node)| *node));
    for file in &resolved_files {
        for &(_, node, this, ret) in &file.functions {
            referenced.extend([node, this, ret]);
        }
        for &(_, node, _) in &file.callsites {
            referenced.insert(node);
        }
    }

    let text_of = db
        .semantic_nodes()
        .iter()
        .map(|node| (node.id, node.stable_key))
        .collect::<BTreeMap<_, _>>();
    let mut texts = referenced
        .iter()
        .map(|node| {
            let key = text_of
                .get(node)
                .ok_or_else(|| anyhow::anyhow!("constraint names an unknown node {node:?}"))?;
            Ok((interner.resolve(*key).to_string(), *node))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    texts.sort();
    if let Some(pair) = texts.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        anyhow::bail!("two nodes share the text {:?}", pair[0].0);
    }
    let number = texts
        .iter()
        .enumerate()
        .map(|(index, (_, node))| (*node, u32::try_from(index).expect("node count fits u32")))
        .collect::<BTreeMap<_, _>>();
    let number_of = |node: SemanticNodeId| number[&node];

    let files = db
        .files()
        .iter()
        .map(|file| (file.id, file))
        .collect::<BTreeMap<_, _>>();
    let function_facts = db
        .functions()
        .iter()
        .map(|function| (function.id, function))
        .collect::<BTreeMap<_, _>>();
    let callsite_facts = db
        .call_sites()
        .iter()
        .map(|site| (site.id, site))
        .collect::<BTreeMap<_, _>>();
    let kind_of = db
        .semantic_nodes()
        .iter()
        .map(|node| (node.id, node.kind.clone()))
        .collect::<BTreeMap<_, _>>();
    let node_roles = texts
        .iter()
        .map(|(_, node_id)| {
            let kind = kind_of
                .get(node_id)
                .ok_or_else(|| anyhow::anyhow!("referenced node {node_id:?} missing kind"))?;
            Ok(match kind {
                NodeKind::Function(_) => NodeRole::Function,
                NodeKind::Callsite(_) => NodeRole::Callsite,
                NodeKind::FunctionParam(_, _) => NodeRole::FunctionParam,
                NodeKind::FunctionRest(_) => NodeRole::FunctionRest,
                NodeKind::FunctionThis(_) => NodeRole::FunctionThis,
                NodeKind::FunctionReturn(_) => NodeRole::FunctionReturn,
                NodeKind::AbstractObject(_) => NodeRole::AbstractObject,
                NodeKind::Place(_) => NodeRole::Place,
                NodeKind::Scope(_) => NodeRole::Scope,
                NodeKind::Module(_) => NodeRole::Module,
                NodeKind::Package(_) => NodeRole::Package,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut seen_function_nodes = BTreeSet::new();
    let mut functions_by_file = BTreeMap::<
        crate::internal_core::FileId,
        Vec<(SemanticNodeId, &crate::analysis_api::FunctionFact)>,
    >::new();
    for (node, _) in inputs.callable_objects.values() {
        if !seen_function_nodes.insert(*node) {
            continue;
        }
        let Some(NodeKind::Function(id)) = kind_of.get(node) else {
            continue;
        };
        let Some(function) = function_facts.get(id) else {
            continue;
        };
        if !files.contains_key(&function.file) {
            continue;
        }
        functions_by_file
            .entry(function.file)
            .or_default()
            .push((*node, *function));
    }

    let mut function_file_by_node = BTreeMap::<SemanticNodeId, crate::internal_core::FileId>::new();
    let mut functions = Vec::new();
    for (file_id, file_fns) in functions_by_file {
        let file = files[&file_id];
        let specs: Vec<FileFunctionSpec<'_>> = file_fns
            .iter()
            .map(|(node, func)| FileFunctionSpec {
                start: func.span.start_byte,
                end: func.span.end_byte,
                raw_name: func.name.as_str(),
                is_module: func.name == TS_JS_MODULE_FUNCTION_NAME,
                tie_breaker: texts[number_of(*node) as usize].0.as_str(),
            })
            .collect();
        let identities =
            compute_file_function_identities(&file.relative_path, &file.source, &specs)?;
        for ((node, func), identity) in file_fns.into_iter().zip(identities) {
            function_file_by_node.insert(node, file_id);
            functions.push(FunctionEntry {
                node: number_of(node),
                name: func.name.clone(),
                start: func.span.start_byte,
                end: func.span.end_byte,
                identity,
            });
        }
    }
    functions.sort_by_key(|function| function.node);

    let mut callsites_by_file = BTreeMap::<
        crate::internal_core::FileId,
        Vec<(
            &crate::ts::points_to::TsPointsToCallsite,
            &crate::analysis_neutral::calls::facts::CallSiteFact,
        )>,
    >::new();
    for site in &inputs.callsites {
        let Some(NodeKind::Callsite(id)) = kind_of.get(&site.callsite_node) else {
            continue;
        };
        let Some(fact) = callsite_facts.get(id) else {
            continue;
        };
        let Some(&caller_file) = function_file_by_node.get(&site.caller_node) else {
            continue;
        };
        if fact.file != caller_file || !files.contains_key(&fact.file) {
            continue;
        }
        callsites_by_file
            .entry(fact.file)
            .or_default()
            .push((site, *fact));
    }

    let mut callsites = Vec::new();
    for (file_id, file_sites) in callsites_by_file {
        let file = files[&file_id];
        let specs: Vec<FileCallsiteSpec<'_>> = file_sites
            .iter()
            .map(|(site, fact)| FileCallsiteSpec {
                caller: number_of(site.caller_node),
                start: fact.span.start_byte,
                end: fact.span.end_byte,
                tie_breaker: texts[number_of(site.callsite_node) as usize].0.as_str(),
            })
            .collect();
        let identities =
            compute_file_callsite_identities(&file.relative_path, &file.source, &specs)?;
        for ((site, fact), identity) in file_sites.into_iter().zip(identities) {
            callsites.push(CallsiteEntry {
                node: number_of(site.callsite_node),
                caller: number_of(site.caller_node),
                start: fact.span.start_byte,
                end: fact.span.end_byte,
                identity,
                precision: site.precision,
                constraint: interner.resolve(site.constraint_stable_key).to_string(),
            });
        }
    }
    callsites.sort_by_key(|site| site.node);

    let mut signature_entries = signatures
        .iter()
        .map(|(function, places)| {
            let mut entry = SignatureEntry {
                function: number_of(*function),
                ..SignatureEntry::default()
            };
            for (place, node) in places {
                let node = number_of(*node);
                match place {
                    Place::Param(position) => entry.params.push((*position, node)),
                    Place::Rest => entry.rest = Some(node),
                    Place::This => entry.this = Some(node),
                    Place::Return => entry.ret = Some(node),
                }
            }
            entry.params.sort_unstable();
            entry
        })
        .collect::<Vec<_>>();
    signature_entries.sort_by_key(|entry| entry.function);

    let entry_of =
        |constraint: &ConstraintFact| to_constraint_entry(&interner, constraint, &number);
    let mut constraint_entries = constraints
        .iter()
        .map(|constraint| entry_of(constraint))
        .collect::<Vec<_>>();
    constraint_entries.sort();
    constraint_entries.dedup();

    let mut surviving = Vec::with_capacity(surviving_base.len());
    for constraint in &surviving_base {
        let entry = entry_of(constraint);
        let index = constraint_entries.binary_search(&entry).map_err(|_| {
            anyhow::anyhow!(
                "surviving base constraint {:?} missing from final constraint table",
                entry.key
            )
        })?;
        surviving.push(u32::try_from(index).expect("constraint count fits u32"));
    }
    surviving.sort_unstable();
    surviving.dedup();
    let surviving_entries = surviving
        .iter()
        .map(|&index| &constraint_entries[index as usize])
        .collect::<BTreeSet<_>>();
    let mut displaced = displaced_base
        .iter()
        .map(entry_of)
        .filter(|entry| !surviving_entries.contains(entry))
        .collect::<Vec<_>>();
    displaced.sort();
    displaced.dedup();

    let file_boundaries = resolved_files
        .into_iter()
        .map(|resolved| TsFileBoundary {
            path: resolved.path,
            flows: resolved.flows,
            requests: resolved.requests,
            functions: resolved
                .functions
                .into_iter()
                .map(|(span, node, this, ret)| TsFileFunctionEntry {
                    span,
                    node: number_of(node),
                    this: number_of(this),
                    ret: number_of(ret),
                })
                .collect(),
            callsites: resolved
                .callsites
                .into_iter()
                .map(|(span, node, site_key)| TsFileCallsiteEntry {
                    span,
                    node: number_of(node),
                    site_key,
                })
                .collect(),
        })
        .collect::<Vec<_>>();

    let mut sites = site_answers(&inputs, &result)
        .into_iter()
        .map(|answer| {
            let mut targets = answer
                .targets
                .iter()
                .map(|target| number_of(*target))
                .collect::<Vec<_>>();
            targets.sort_unstable();
            SiteEntry {
                callsite: number_of(answer.callsite),
                status: answer.status,
                claim: answer.claim,
                targets,
            }
        })
        .collect::<Vec<_>>();
    sites.sort_by_key(|site| site.callsite);

    let boundary = boundary(
        &texts,
        &constraint_entries,
        TsBaseConstraints {
            surviving,
            displaced,
        },
        file_boundaries,
    );
    Ok(PackageGraph {
        identity,
        nodes: texts.into_iter().map(|(text, _)| text).collect(),
        node_roles,
        functions,
        callsites,
        signatures: signature_entries,
        constraints: constraint_entries,
        sites,
        boundary,
        budget: BudgetEntry {
            status: result.points_to.budget_status,
            events: result.points_to.budget_reasons.iter().cloned().collect(),
        },
    })
}

fn to_constraint_entry(
    interner: &StableKeyInterner,
    constraint: &ConstraintFact,
    number: &BTreeMap<SemanticNodeId, u32>,
) -> ConstraintEntry {
    let mut kind = constraint.kind.clone();
    kind.remap_nodes(|node| SemanticNodeId(u64::from(number[&node])));
    ConstraintEntry {
        kind,
        status: constraint.status,
        precision: constraint.precision,
        key: interner.resolve(constraint.stable_key).to_string(),
    }
}

/// The imports the package does not hold, its module places, guard width, and
/// pre-projection TS value-flow boundary. Uses the already captured flows
/// without lowering source a second time.
fn boundary(
    texts: &[(String, SemanticNodeId)],
    constraints: &[ConstraintEntry],
    base: TsBaseConstraints,
    files: Vec<TsFileBoundary>,
) -> Boundary<TsBoundary> {
    let number = texts
        .iter()
        .enumerate()
        .map(|(index, (text, _))| {
            let number = u32::try_from(index).expect("node count fits u32");
            (text.as_str(), number)
        })
        .collect::<BTreeMap<_, _>>();
    let place = |identity: String| {
        number
            .get(node_key_from_identity("value_flow", &identity).as_str())
            .copied()
    };
    let copies = constraints
        .iter()
        .filter_map(|constraint| match constraint.kind {
            ConstraintKind::CopyEdge { dst, src } => {
                Some((ConstraintEntry::node(dst), ConstraintEntry::node(src)))
            }
            _ => None,
        })
        .collect::<BTreeSet<_>>();

    let mut imports = Vec::new();
    let mut modules = Vec::new();
    let mut guard_arguments = 0u8;
    for file in &files {
        let widest = file
            .flows
            .functions
            .iter()
            .map(|function| function.params)
            .max();
        guard_arguments = guard_arguments.max(widest.unwrap_or(0));
        let path = &file.path;
        let module = place(format!("{path}#module"));
        let namespace = place(format!("{path}#namespace"));
        if module.is_some() || namespace.is_some() {
            modules.push(ModuleEntry {
                file: path.clone(),
                module,
                namespace,
            });
        }
        let Some(open) = place(format!("{path}#open")) else {
            continue;
        };
        for (request, specifier) in file.flows.requests.iter().enumerate() {
            for (value, name) in [
                (ModuleValue::Module, "module"),
                (ModuleValue::Namespace, "namespace"),
            ] {
                let Some(at) = place(format!("{path}#request#{name}#{request}")) else {
                    continue;
                };
                if copies.contains(&(at, open)) {
                    imports.push(ImportEntry {
                        file: path.clone(),
                        specifier: specifier.specifier.to_string(),
                        syntax: specifier.syntax,
                        value,
                        place: at,
                        open,
                    });
                }
            }
        }
    }
    imports.sort();
    modules.sort();
    Boundary {
        imports,
        modules,
        guard_arguments,
        language: TsBoundary { base, files },
    }
}

enum Place {
    Param(usize),
    Rest,
    This,
    Return,
}

/// The parameter, rest, `this` and return places of each function node.
fn signature_places(
    db: &impl AnalysisHost,
) -> BTreeMap<SemanticNodeId, Vec<(Place, SemanticNodeId)>> {
    let function_node = db
        .semantic_nodes()
        .iter()
        .filter_map(|node| match node.kind {
            NodeKind::Function(function) => Some((function, node.id)),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    let mut places = BTreeMap::<_, Vec<_>>::new();
    for node in db.semantic_nodes() {
        let (function, place) = match node.kind {
            NodeKind::FunctionParam(function, position) => {
                (function, Place::Param(usize::from(position)))
            }
            NodeKind::FunctionRest(function) => (function, Place::Rest),
            NodeKind::FunctionThis(function) => (function, Place::This),
            NodeKind::FunctionReturn(function) => (function, Place::Return),
            _ => continue,
        };
        if let Some(function) = function_node.get(&function) {
            places.entry(*function).or_default().push((place, node.id));
        }
    }
    places
}

/// One exported package graph produced from an entry-driven tree selection.
#[cfg(feature = "lang-typescript")]
pub(crate) struct SelectedPackageGraph {
    pub(crate) name: String,
    pub(crate) root: std::path::PathBuf,
    pub(crate) graph: TsPackageGraph,
    pub(crate) diagnostics: Vec<crate::diagnostics::Diagnostic>,
}

/// Package graphs and cross-package link tree built from an entry-driven
/// selection over a repository root.
#[cfg(feature = "lang-typescript")]
pub(crate) struct SelectedTreeBuild {
    pub(crate) selection: crate::ts::module_graph::selection::SelectionOutput,
    pub(crate) packages: Vec<SelectedPackageGraph>,
    pub(crate) tree: Tree,
    pub(crate) selection_ms: u128,
    pub(crate) packages_ms: u128,
    pub(crate) link_ms: u128,
}

/// Builds one [`TsPackageGraph`] per JS/TS-bearing package reached from `seeds`
/// under `config`, plus the cross-package [`Tree`] derived from that selection.
///
/// Uses the same explicit-file [`crate::analysis_kernel::AnalysisKernel`] and
/// [`export_with_entry`] path for every selected package.
#[cfg(feature = "lang-typescript")]
#[cfg_attr(not(any(test, feature = "eval")), allow(dead_code))]
pub(crate) fn build_selected_package_graphs(
    root: &Path,
    seeds: &[crate::ts::module_graph::selection::SelectionRoot],
    config: &crate::ts::module_graph::TsResolverConfig,
    plan: &crate::analysis_plan::AnalysisPlan,
    parallel: bool,
) -> anyhow::Result<SelectedTreeBuild> {
    use crate::analysis_kernel::AnalysisKernel;
    use crate::config::LoadedConfig;
    use crate::ts::module_graph::selection::select_from_entries;

    let _ = plan;
    let sel_started = std::time::Instant::now();
    let selection = select_from_entries(root, seeds, config)?;
    let selection_ms = sel_started.elapsed().as_millis();
    if selection.whole_source_files.is_empty() {
        anyhow::bail!("entry selection produced no TS/JS source files");
    }

    let pkg_started = std::time::Instant::now();
    let conditions = config.entry_conditions();
    let mut packages = Vec::new();
    for pkg in &selection.packages {
        if pkg.source_files.is_empty() {
            continue;
        }
        let entry = EntryConfig::read(&pkg.root, &conditions);
        let pkg_loaded = LoadedConfig::for_isolated_package_unit(&pkg.root);
        let pkg_out = AnalysisKernel::run_for_isolated_ts_package_build(
            &pkg_loaded,
            &pkg.source_files,
            config.clone(),
            parallel,
        )?;
        let graph = export_with_entry(&pkg_out.db, pkg_out.ts_capture, &pkg.root, None, entry)?;
        packages.push(SelectedPackageGraph {
            name: pkg.name.clone(),
            root: pkg.root.clone(),
            graph,
            diagnostics: pkg_out.diagnostics,
        });
    }
    let packages_ms = pkg_started.elapsed().as_millis();

    let link_started = std::time::Instant::now();
    let refs = packages
        .iter()
        .map(|pkg| (pkg.name.as_str(), pkg.root.as_path(), &pkg.graph))
        .collect::<Vec<_>>();
    let tree = Tree::from_selection(&selection, &refs);
    let link_ms = link_started.elapsed().as_millis();

    Ok(SelectedTreeBuild {
        selection,
        packages,
        tree,
        selection_ms,
        packages_ms,
        link_ms,
    })
}

/// Builds and stitches every package graph reached from `seeds` under `config`.
#[cfg(feature = "lang-typescript")]
#[cfg_attr(not(any(test, feature = "eval")), allow(dead_code))]
pub(crate) fn stitch_selected_tree(
    root: &Path,
    seeds: &[crate::ts::module_graph::selection::SelectionRoot],
    config: &crate::ts::module_graph::TsResolverConfig,
    plan: &crate::analysis_plan::AnalysisPlan,
    parallel: bool,
) -> anyhow::Result<(SelectedTreeBuild, Stitched, StitchTimings)> {
    let build = build_selected_package_graphs(root, seeds, config, plan, parallel)?;
    let named = build
        .packages
        .iter()
        .map(|pkg| (pkg.name.as_str(), &pkg.graph))
        .collect::<Vec<_>>();
    let (stitched, timings) =
        stitch_with_timings(&named, &build.tree).map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok((build, stitched, timings))
}

#[cfg(feature = "lang-typescript")]
pub(crate) mod codec;
mod stitch;
pub(crate) use stitch::{
    OpenImport, ProjectedSignatureNodes, ProjectedStitch, StitchError, StitchTimings, Stitched,
    Tree, project_stitched_graphs, stitch, stitch_with_budget_and_timings, stitch_with_timings,
};

// The tests export a TS/JS fixture, which only the TypeScript frontend reads.
#[cfg(all(test, feature = "lang-typescript"))]
mod tests;
