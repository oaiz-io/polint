//! Lookup indexes behind the call-graph, Go type, and related Go test fact views.
//!
//! Built once per database on first use and dropped whenever a fact store
//! changes, like the other fact-view indexes.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::fact_index::FilePositions;
#[cfg(feature = "engine")]
use crate::analysis::refined_calls::facts::RefinedCallEdgeFact;
#[cfg(feature = "engine")]
use crate::analysis_neutral::calls::facts::{
    CallAlgorithm, CallPrecision, CallTargetStatus, ClaimTier,
};
#[cfg(feature = "engine")]
use crate::analysis_neutral::ids::CallSiteId;
use crate::core::{AnalysisDb, FileId, FunctionId, Language, Span, SymbolId, TestFact};
use crate::sdk::facts::{CallEdgeAlgorithm, CallEdgePrecision};
use crate::snapshot_protocol::SnapshotCallEdge;

/// The call graph rules read: the refined call layer's edges that claim a
/// target, by caller and by callee.
///
/// The refined layer holds every base call target and each refinement tier's
/// edges. Keep the strongest claim per site and callee separately for
/// direct invocation and scheduled work, even if they name the same import.
#[cfg(feature = "engine")]
#[derive(Debug, Clone, Default)]
pub(crate) struct CallGraphIndex {
    /// Indices into the refined call-edge family, in its storage order.
    pub(crate) edges: Vec<usize>,
    /// For each edge, the index of its call site in the call-site family.
    pub(crate) sites: Vec<usize>,
    /// For each edge, the precision it claims.
    pub(crate) precisions: Vec<CallPrecision>,
    pub(crate) by_caller: HashMap<FunctionId, Vec<u32>>,
    pub(crate) by_callee: HashMap<FunctionId, Vec<u32>>,
}

#[cfg(not(feature = "engine"))]
#[derive(Debug, Clone, Default)]
pub(crate) struct CallGraphIndex {
    len: usize,
    pub(crate) by_caller: HashMap<FunctionId, Vec<u32>>,
    pub(crate) by_callee: HashMap<FunctionId, Vec<u32>>,
}

/// What an edge calls.
#[cfg(feature = "engine")]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CalleeKey<'a> {
    Function(FunctionId),
    Symbol(SymbolId),
    Label(&'a str),
}

#[cfg(feature = "engine")]
impl CallGraphIndex {
    pub(crate) fn build(db: &AnalysisDb) -> Self {
        Self::from_rows(db, db.refined_call_edges().iter())
    }

    fn from_rows<'a>(db: &AnalysisDb, rows: impl Iterator<Item = &'a RefinedCallEdgeFact>) -> Self {
        let site_index = db
            .call_sites()
            .iter()
            .enumerate()
            .map(|(index, site)| (site.id, index))
            .collect::<HashMap<CallSiteId, usize>>();
        let mut index = Self::default();
        let mut by_key = HashMap::new();
        for (row, edge) in rows.enumerate() {
            let (Some(precision), Some(callee)) = (claimed_precision(edge), callee_key(edge))
            else {
                continue;
            };
            let Some(&site) = site_index.get(&edge.site) else {
                continue;
            };
            let key = (edge.site, callee, edge.is_scheduled_callback());
            if let Some(&kept) = by_key.get(&key) {
                let kept = kept as usize;
                if claim_rank(precision) < claim_rank(index.precisions[kept]) {
                    index.edges[kept] = row;
                    index.precisions[kept] = precision;
                }
                continue;
            }
            let id = u32::try_from(index.edges.len()).expect("fewer than 2^32 call edges");
            index.edges.push(row);
            index.sites.push(site);
            index.precisions.push(precision);
            index.by_caller.entry(edge.caller).or_default().push(id);
            if let CalleeKey::Function(callee) = key.1 {
                index.by_callee.entry(callee).or_default().push(id);
            }
            by_key.insert(key, id);
        }
        index
    }

    pub(crate) fn len(&self) -> usize {
        self.edges.len()
    }

    pub(crate) fn edge<'a>(&self, db: &'a AnalysisDb, edge: u32) -> IndexedCallEdge<'a> {
        self.edge_of(
            db,
            edge,
            &db.refined_call_edges()[self.edges[edge as usize]],
        )
    }

    fn edge_of<'a>(
        &self,
        db: &'a AnalysisDb,
        edge: u32,
        refined: &'a RefinedCallEdgeFact,
    ) -> IndexedCallEdge<'a> {
        let edge = edge as usize;
        let site = &db.call_sites()[self.sites[edge]];
        IndexedCallEdge {
            caller: refined.caller,
            function: refined.target_function,
            symbol: refined.target_symbol,
            label: refined.synthetic_target.as_deref().unwrap_or_default(),
            file: site.file,
            span: &site.span,
            precision: self.precisions[edge],
            algorithm: refined.algorithm,
        }
    }

    pub(crate) fn to_snapshot_edges(&self, db: &AnalysisDb) -> Vec<SnapshotCallEdge> {
        (0..self.edges.len())
            .map(|index| {
                self.edge(
                    db,
                    u32::try_from(index).expect("fewer than 2^32 call edges"),
                )
                .to_snapshot()
            })
            .collect()
    }
}

/// The call rows as the engine left them, at the sites a correction changed.
#[cfg(feature = "engine")]
#[derive(Debug, Clone, Default)]
pub(crate) struct CorrectedCalls {
    pub(crate) sites: std::collections::BTreeSet<CallSiteId>,
    /// Each row with its position among all rows of the engine.
    pub(crate) engine_rows: Vec<(usize, RefinedCallEdgeFact)>,
}

/// How the call graph differs from the one the engine alone gives: the corrected
/// edges, and the engine's own edges at the calls they are at.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(serde::Serialize))]
pub(crate) struct CallGraphCorrections {
    /// The corrections files that corrected edges are from.
    files: Vec<String>,
    /// Corrected edges, each with its file, by position in the call graph.
    corrected: Vec<(u32, u32)>,
    /// Every edge at a corrected call, by position in the call graph.
    replaced: Vec<u32>,
    /// The engine's edges at those calls, by position among all its edges.
    engine: Vec<(u32, SnapshotCallEdge)>,
}

impl CallGraphCorrections {
    /// One value in every field, for the pinned wire format.
    #[cfg(all(test, feature = "engine"))]
    pub(crate) fn for_test(edges: Vec<SnapshotCallEdge>) -> Self {
        Self {
            files: vec![".polint/corrections/a.json".to_string()],
            corrected: vec![(1, 0)],
            replaced: vec![1],
            engine: (2..).zip(edges).collect(),
        }
    }

    #[cfg(feature = "engine")]
    pub(crate) fn build(db: &AnalysisDb) -> Self {
        let Some(corrected) = db.corrected_calls() else {
            return Self::default();
        };
        let mut out = Self::default();
        let rows = db.refined_call_edges();
        let index = db.call_graph_index();
        let mut files = HashMap::new();
        for (position, row) in index.edges.iter().enumerate() {
            let position = u32::try_from(position).expect("fewer than 2^32 call edges");
            let row = &rows[*row];
            if corrected.sites.contains(&row.site) {
                out.replaced.push(position);
            }
            if let Some(file) = row.correction() {
                let at = *files.entry(file).or_insert_with(|| {
                    out.files.push(file.to_string());
                    u32::try_from(out.files.len() - 1).expect("few corrections files")
                });
                out.corrected.push((position, at));
            }
        }

        let mut kept = rows
            .iter()
            .filter(|row| !corrected.sites.contains(&row.site));
        let mut changed = corrected.engine_rows.iter().peekable();
        let mut engine_rows = Vec::with_capacity(rows.len());
        loop {
            let here = changed.next_if(|(position, _)| *position == engine_rows.len());
            match here.map(|(_, row)| row).or_else(|| kept.next()) {
                Some(row) => engine_rows.push(row),
                None => break,
            }
        }
        let engine = CallGraphIndex::from_rows(db, engine_rows.iter().copied());
        for (position, row) in engine.edges.iter().enumerate() {
            let row = engine_rows[*row];
            if corrected.sites.contains(&row.site) {
                let position = u32::try_from(position).expect("fewer than 2^32 call edges");
                let edge = engine.edge_of(db, position, row).to_snapshot();
                out.engine.push((position, edge));
            }
        }
        out
    }

    #[cfg(feature = "engine")]
    pub(crate) fn is_empty(&self) -> bool {
        self.replaced.is_empty() && self.engine.is_empty()
    }

    /// The corrections file of the edge at `position` in the call graph.
    pub(crate) fn file(&self, position: u32) -> Option<&str> {
        let at = self
            .corrected
            .binary_search_by_key(&position, |(position, _)| *position)
            .ok()?;
        let (_, file) = self.corrected[at];
        self.files.get(file as usize).map(String::as_str)
    }

    /// The engine's edges in its order: each a position in the call graph of
    /// `len` edges, or an edge that is not there.
    pub(crate) fn engine_edges(
        &self,
        len: usize,
    ) -> impl Iterator<Item = Result<u32, &SnapshotCallEdge>> {
        let mut engine = self.engine.iter().peekable();
        let mut replaced = self.replaced.iter().copied().peekable();
        let mut kept = (0..u32::try_from(len).expect("fewer than 2^32 call edges"))
            .filter(move |edge| replaced.next_if_eq(edge).is_none());
        let mut position = 0;
        std::iter::from_fn(move || {
            let here = engine.next_if(|(at, _)| *at == position);
            position += 1;
            match here {
                Some((_, edge)) => Some(Err(edge)),
                None => kept.next().map(Ok),
            }
        })
    }
}

#[cfg(not(feature = "engine"))]
impl CallGraphIndex {
    pub(crate) fn build(db: &AnalysisDb) -> Self {
        let edges = db.snapshot_call_graph_edges();
        let mut index = Self {
            len: edges.len(),
            by_caller: HashMap::new(),
            by_callee: HashMap::new(),
        };
        for (pos, edge) in edges.iter().enumerate() {
            let id = u32::try_from(pos).expect("fewer than 2^32 call edges");
            index.by_caller.entry(edge.caller).or_default().push(id);
            if let Some(callee) = edge.function {
                index.by_callee.entry(callee).or_default().push(id);
            }
        }
        index
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn edge<'a>(&self, db: &'a AnalysisDb, edge: u32) -> IndexedCallEdge<'a> {
        let edge = &db.snapshot_call_graph_edges()[edge as usize];
        IndexedCallEdge {
            caller: edge.caller,
            function: edge.function,
            symbol: edge.symbol,
            label: edge.label.as_str(),
            file: edge.file,
            span: &edge.span,
            precision: edge.precision,
            algorithm: edge.algorithm,
        }
    }
}

/// One call-graph edge projected for the call-graph index.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IndexedCallEdge<'a> {
    pub(crate) caller: FunctionId,
    pub(crate) function: Option<FunctionId>,
    pub(crate) symbol: Option<SymbolId>,
    /// The callee's label when it is neither a function nor a symbol.
    pub(crate) label: &'a str,
    pub(crate) file: FileId,
    pub(crate) span: &'a Span,
    /// The precision the edge claims, after its status capped it.
    #[cfg(feature = "engine")]
    pub(crate) precision: CallPrecision,
    #[cfg(not(feature = "engine"))]
    pub(crate) precision: CallEdgePrecision,
    #[cfg(feature = "engine")]
    pub(crate) algorithm: CallAlgorithm,
    #[cfg(not(feature = "engine"))]
    pub(crate) algorithm: CallEdgeAlgorithm,
}

#[cfg(feature = "engine")]
impl IndexedCallEdge<'_> {
    fn to_snapshot(self) -> SnapshotCallEdge {
        SnapshotCallEdge {
            caller: self.caller,
            function: self.function,
            symbol: self.symbol,
            label: self.label.to_string(),
            file: self.file,
            span: self.span.clone(),
            precision: self.sdk_precision(),
            algorithm: self.sdk_algorithm(),
        }
    }

    pub(crate) fn sdk_precision(self) -> CallEdgePrecision {
        sdk_precision(self.precision)
    }

    pub(crate) fn sdk_algorithm(self) -> CallEdgeAlgorithm {
        sdk_algorithm(self.algorithm)
    }
}

#[cfg(not(feature = "engine"))]
impl IndexedCallEdge<'_> {
    pub(crate) fn sdk_precision(self) -> CallEdgePrecision {
        self.precision
    }

    pub(crate) fn sdk_algorithm(self) -> CallEdgeAlgorithm {
        self.algorithm
    }
}

/// The precision a refined edge claims for its target, or `None` when it
/// claims no target. A resolved edge claims its precision; an ambiguous edge
/// names one of several candidates, so it claims no more than conservative.
#[cfg(feature = "engine")]
pub(crate) fn claimed_precision(edge: &RefinedCallEdgeFact) -> Option<CallPrecision> {
    match edge.status {
        CallTargetStatus::Resolved => Some(edge.precision),
        CallTargetStatus::Ambiguous if edge.precision.tier() == ClaimTier::Exact => {
            Some(CallPrecision::Conservative)
        }
        CallTargetStatus::Ambiguous => Some(edge.precision),
        CallTargetStatus::Unresolved
        | CallTargetStatus::Unsupported
        | CallTargetStatus::SetupMissing
        | CallTargetStatus::BudgetExceeded
        | CallTargetStatus::Rejected
        | CallTargetStatus::Unreachable => None,
    }
}

#[cfg(feature = "engine")]
fn sdk_precision(precision: CallPrecision) -> CallEdgePrecision {
    match precision {
        CallPrecision::Exact => CallEdgePrecision::Exact,
        CallPrecision::SetupAware => CallEdgePrecision::SetupAware,
        CallPrecision::Conservative | CallPrecision::Ambiguous => CallEdgePrecision::Conservative,
        CallPrecision::Heuristic | CallPrecision::Unknown | CallPrecision::Unsupported => {
            CallEdgePrecision::Heuristic
        }
    }
}

#[cfg(feature = "engine")]
fn sdk_algorithm(algorithm: CallAlgorithm) -> CallEdgeAlgorithm {
    match algorithm {
        CallAlgorithm::GoStatic => CallEdgeAlgorithm::Static,
        CallAlgorithm::GoVta => CallEdgeAlgorithm::VariableTypeAnalysis,
        CallAlgorithm::GoCha | CallAlgorithm::GoRta => CallEdgeAlgorithm::ClassHierarchy,
        CallAlgorithm::TypeHierarchy => CallEdgeAlgorithm::TypeHierarchy,
        CallAlgorithm::PointsTo => CallEdgeAlgorithm::PointsTo,
        CallAlgorithm::SummaryAssisted => CallEdgeAlgorithm::Summary,
        CallAlgorithm::FrameworkModel | CallAlgorithm::RepoModel => CallEdgeAlgorithm::Model,
        CallAlgorithm::Recorded => CallEdgeAlgorithm::Recorded,
        CallAlgorithm::Reviewed => CallEdgeAlgorithm::Reviewed,
        CallAlgorithm::SyntaxOnly
        | CallAlgorithm::DirectReference
        | CallAlgorithm::ImportBinding
        | CallAlgorithm::ConstructorBinding
        | CallAlgorithm::StaticMember
        | CallAlgorithm::DirectMember
        | CallAlgorithm::Unsupported => CallEdgeAlgorithm::Syntactic,
    }
}

/// The callee of an edge that is a call-graph edge: a function, a symbol, or
/// a label other than a type conversion, which is written like a call but
/// calls nothing.
#[cfg(feature = "engine")]
fn callee_key(edge: &RefinedCallEdgeFact) -> Option<CalleeKey<'_>> {
    if let Some(function) = edge.target_function {
        return Some(CalleeKey::Function(function));
    }
    if let Some(symbol) = edge.target_symbol {
        return Some(CalleeKey::Symbol(symbol));
    }
    edge.synthetic_target
        .as_deref()
        .filter(|label| !label.is_empty() && !label.starts_with("go:conversion:"))
        .map(CalleeKey::Label)
}

/// Orders precisions by the claim they make, strongest first, and by the
/// precision within one tier.
#[cfg(feature = "engine")]
pub(crate) fn claim_rank(precision: CallPrecision) -> (ClaimTier, CallPrecision) {
    (precision.tier(), precision)
}

/// The typed Go frontend's rows, joined to the syntax functions and grouped
/// by the names rules ask about.
#[derive(Debug, Clone, Default)]
pub(crate) struct GoTypesIndex {
    pub(crate) function_by_id: HashMap<FunctionId, usize>,
    /// The syntax function each typed function identity (`pkg.F`,
    /// `(*pkg.T).M`) names, and back.
    pub(crate) function_by_qualified: HashMap<String, FunctionId>,
    pub(crate) qualified_by_function: HashMap<FunctionId, String>,
    pub(crate) params_by_function: HashMap<String, Vec<usize>>,
    pub(crate) fields_by_owner: HashMap<String, Vec<usize>>,
    pub(crate) instantiations_by_generic: HashMap<String, Vec<usize>>,
    pub(crate) method_set_by_type: HashMap<String, usize>,
    pub(crate) implements_by_type: HashMap<String, Vec<usize>>,
    pub(crate) implementers_by_interface: HashMap<String, Vec<usize>>,
}

impl GoTypesIndex {
    pub(crate) fn build(db: &AnalysisDb) -> Self {
        let mut index = Self::default();
        let mut syntax_functions = HashMap::<(crate::core::FileId, u32, u32), Vec<_>>::new();
        for function in db
            .functions()
            .iter()
            .filter(|function| function.language == Language::Go)
        {
            syntax_functions
                .entry((
                    function.file,
                    function.span.start_byte,
                    function.span.end_byte,
                ))
                .or_default()
                .push(function);
        }
        for (position, function) in db.go_semantic_functions().iter().enumerate() {
            let (Some(file), Some(span)) = (function.file, function.span.as_ref()) else {
                continue;
            };
            let Some(syntax) = syntax_functions
                .get(&(file, span.start_byte, span.end_byte))
                .and_then(|candidates| {
                    candidates
                        .iter()
                        .find(|candidate| candidate.name == function.name)
                })
            else {
                continue;
            };
            index.function_by_id.entry(syntax.id).or_insert(position);
            index
                .function_by_qualified
                .entry(function.qualified.clone())
                .or_insert(syntax.id);
            index
                .qualified_by_function
                .entry(syntax.id)
                .or_insert_with(|| function.qualified.clone());
        }
        for (position, param) in db.go_semantic_params().iter().enumerate() {
            index
                .params_by_function
                .entry(param.function.clone())
                .or_default()
                .push(position);
        }
        for (position, field) in db.go_semantic_fields().iter().enumerate() {
            index
                .fields_by_owner
                .entry(field.owner.clone())
                .or_default()
                .push(position);
        }
        for (position, instantiation) in db.go_semantic_instantiations().iter().enumerate() {
            index
                .instantiations_by_generic
                .entry(instantiation.generic.clone())
                .or_default()
                .push(position);
        }
        for (position, method_set) in db.go_semantic_method_sets().iter().enumerate() {
            index
                .method_set_by_type
                .entry(method_set.type_name.clone())
                .or_insert(position);
        }
        for (position, implements) in db.go_semantic_implements().iter().enumerate() {
            index
                .implements_by_type
                .entry(implements.type_name.clone())
                .or_default()
                .push(position);
            index
                .implementers_by_interface
                .entry(implements.interface.clone())
                .or_default()
                .push(position);
        }
        index
    }
}

/// Returns whether `path` names a Go `*_test.go` file.
pub(crate) fn is_go_test_file_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with("_test.go"))
}

/// Directory-keyed lookup index behind [`crate::sdk::facts::GoTests::related_for_file`].
///
/// Companion tests (`*_test.go` files) are indexed by parent directory, while
/// any test facts attached directly to non-test Go source files are indexed by
/// file ID. Both buckets retain ascending database positions so querying a
/// source file merges them in exact original database order.
#[derive(Debug, Clone, Default)]
pub(crate) struct GoRelatedTestsIndex {
    companion_by_dir: HashMap<PathBuf, FilePositions>,
    inline_by_file: HashMap<FileId, FilePositions>,
}

impl GoRelatedTestsIndex {
    pub(crate) fn build(db: &AnalysisDb) -> Self {
        let tests = db.tests();
        if tests.is_empty() {
            return Self::default();
        }
        let mut index = Self::default();
        for (pos, test) in tests.iter().enumerate() {
            let Some(test_file) = db.file(test.file) else {
                continue;
            };
            if test_file.language != Language::Go {
                continue;
            }
            let test_path = Path::new(&test_file.relative_path);
            if is_go_test_file_path(test_path) {
                let Some(dir) = test_path.parent() else {
                    continue;
                };
                if let Some(positions) = index.companion_by_dir.get_mut(dir) {
                    positions.push(pos);
                } else {
                    let mut positions = FilePositions::default();
                    positions.push(pos);
                    index.companion_by_dir.insert(dir.to_path_buf(), positions);
                }
            } else {
                index.inline_by_file.entry(test.file).or_default().push(pos);
            }
        }
        index
    }

    pub(crate) fn related_for_source_file<'a>(
        &self,
        file: FileId,
        source_dir: Option<&Path>,
        tests: &'a [TestFact],
    ) -> Vec<&'a TestFact> {
        let same_file = if self.inline_by_file.is_empty() {
            None
        } else {
            self.inline_by_file.get(&file)
        };
        let companion = source_dir.and_then(|dir| self.companion_by_dir.get(dir));

        match (same_file, companion) {
            (None, None) => Vec::new(),
            (Some(positions), None) | (None, Some(positions)) => {
                let mut result = Vec::with_capacity(positions.len());
                for pos in positions.iter() {
                    if let Some(test) = tests.get(pos) {
                        result.push(test);
                    }
                }
                result
            }
            (Some(same_file), Some(companion)) => {
                let mut result = Vec::with_capacity(same_file.len() + companion.len());
                let mut left = same_file.iter().peekable();
                let mut right = companion.iter().peekable();
                while let (Some(&left_pos), Some(&right_pos)) = (left.peek(), right.peek()) {
                    let next_pos = match left_pos.cmp(&right_pos) {
                        Ordering::Less => {
                            left.next();
                            left_pos
                        }
                        Ordering::Greater => {
                            right.next();
                            right_pos
                        }
                        Ordering::Equal => {
                            left.next();
                            right.next();
                            left_pos
                        }
                    };
                    if let Some(test) = tests.get(next_pos) {
                        result.push(test);
                    }
                }
                for pos in left.chain(right) {
                    if let Some(test) = tests.get(pos) {
                        result.push(test);
                    }
                }
                result
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn linear_related_go_tests(db: &AnalysisDb, file: FileId) -> Vec<&TestFact> {
        let Some(source_file) = db.file(file) else {
            return Vec::new();
        };
        if source_file.language != Language::Go {
            return Vec::new();
        }
        let source_path = Path::new(&source_file.relative_path);
        if is_go_test_file_path(source_path) {
            return db.tests().iter().filter(|test| test.file == file).collect();
        }
        let source_dir = source_path.parent();
        db.tests()
            .iter()
            .filter(|test| {
                if test.file == file {
                    return true;
                }
                let Some(test_file) = db.file(test.file) else {
                    return false;
                };
                if test_file.language != Language::Go {
                    return false;
                }
                let test_path = Path::new(&test_file.relative_path);
                is_go_test_file_path(test_path) && test_path.parent() == source_dir
            })
            .collect()
    }

    fn test_fact(file: FileId, name: &str) -> TestFact {
        TestFact::new(
            file,
            None,
            name.to_string(),
            Span::point(file, 1, 1),
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        )
    }

    #[test]
    fn go_related_tests_index_matches_linear_scan_across_interleaved_and_edge_cases() {
        let mut db = AnalysisDb::new();
        let payment = db.add_file(
            PathBuf::from("src/payments/payment.go"),
            "src/payments/payment.go".to_string(),
            "package payments\n".to_string(),
        );
        let sibling_prod = db.add_file(
            PathBuf::from("src/payments/refund.go"),
            "src/payments/refund.go".to_string(),
            "package payments\n".to_string(),
        );
        let payment_test = db.add_file(
            PathBuf::from("src/payments/payment_test.go"),
            "src/payments/payment_test.go".to_string(),
            "package payments\n".to_string(),
        );
        let refund_test = db.add_file(
            PathBuf::from("src/payments/refund_test.go"),
            "src/payments/refund_test.go".to_string(),
            "package payments\n".to_string(),
        );
        let subdir_test = db.add_file(
            PathBuf::from("src/payments/sub/payment_test.go"),
            "src/payments/sub/payment_test.go".to_string(),
            "package sub\n".to_string(),
        );
        let other_dir_test = db.add_file(
            PathBuf::from("src/users/payment_test.go"),
            "src/users/payment_test.go".to_string(),
            "package users\n".to_string(),
        );
        let root_prod = db.add_file(
            PathBuf::from("root.go"),
            "root.go".to_string(),
            "package main\n".to_string(),
        );
        let root_test = db.add_file(
            PathBuf::from("root_test.go"),
            "root_test.go".to_string(),
            "package main\n".to_string(),
        );
        let ts_file = db.add_file(
            PathBuf::from("src/payments/helper.ts"),
            "src/payments/helper.ts".to_string(),
            "export const ok = true;\n".to_string(),
        );

        // Interleave companion tests before, between, and after inline tests.
        db.push_test(test_fact(payment_test, "TestPaymentEarly"));
        db.push_test(test_fact(payment, "TestInlineOne"));
        db.push_test(test_fact(sibling_prod, "TestSiblingInline"));
        db.push_test(test_fact(refund_test, "TestRefund"));
        db.push_test(test_fact(subdir_test, "TestSubdir"));
        db.push_test(test_fact(payment, "TestInlineTwo"));
        db.push_test(test_fact(payment_test, "TestPaymentLate"));
        db.push_test(test_fact(other_dir_test, "TestUsers"));
        db.push_test(test_fact(root_test, "TestRootCompanion"));
        db.push_test(test_fact(root_prod, "TestRootInline"));
        db.push_test(test_fact(ts_file, "TestNonGo"));
        db.push_test(test_fact(FileId::from_raw(u32::MAX), "TestOutOfDomain"));

        let queried_files = [
            payment,
            sibling_prod,
            payment_test,
            refund_test,
            subdir_test,
            other_dir_test,
            root_prod,
            root_test,
            ts_file,
            FileId::from_raw(999),
        ];
        for (idx, file) in queried_files.into_iter().enumerate() {
            let expected = linear_related_go_tests(&db, file)
                .into_iter()
                .map(|fact| fact.name.as_str())
                .collect::<Vec<_>>();
            let actual = db
                .related_go_tests_for_file(file)
                .into_iter()
                .map(|fact| fact.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "mismatch for queried file index {idx}");
        }

        assert_eq!(
            db.related_go_tests_for_file(payment)
                .into_iter()
                .map(|fact| fact.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "TestPaymentEarly",
                "TestInlineOne",
                "TestRefund",
                "TestInlineTwo",
                "TestPaymentLate",
            ]
        );
        assert_eq!(
            db.related_go_tests_for_file(sibling_prod)
                .into_iter()
                .map(|fact| fact.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "TestPaymentEarly",
                "TestSiblingInline",
                "TestRefund",
                "TestPaymentLate",
            ]
        );
        assert_eq!(
            db.related_go_tests_for_file(payment_test)
                .into_iter()
                .map(|fact| fact.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestPaymentEarly", "TestPaymentLate"]
        );
        assert_eq!(
            db.related_go_tests_for_file(root_prod)
                .into_iter()
                .map(|fact| fact.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestRootCompanion", "TestRootInline"]
        );
    }
}
