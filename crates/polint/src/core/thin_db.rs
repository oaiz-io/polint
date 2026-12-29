//! Lightweight read-only [`AnalysisDb`] compiled into thin-SDK rule hosts
//! (`polint` without the `engine` feature).
//!
//! Hydrates directly from a [`SnapshotRequest`] produced by the `polint`
//! engine binary and routes policy/data-flow queries over [`SnapshotRpcClient`]
//! only when a rule invokes them.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::fact_index::{DenseFileIndex, DenseIdIndex, compare_references};
use super::go_semantic_facts::{
    GoSemanticFieldFact, GoSemanticFunctionFact, GoSemanticImplementsFact,
    GoSemanticInstantiationFact, GoSemanticMethodSetFact, GoSemanticParamFact, GoSemanticRouteFact,
    GoSemanticRouteServeFact,
};
use super::review::{ChangedFile, IndexedChangeset};
use super::view_index::{
    CallGraphCorrections, CallGraphIndex, GoRelatedTestsIndex, GoTypesIndex, is_go_test_file_path,
};
use super::{
    BranchObligation, ComplexityMetricFact, CoverageFact, DefinitionFact, FileId, FileMetricFact,
    FunctionFact, FunctionId, FunctionMetricFact, GoTypeDeclFact, ImportFact, ImportId,
    JsxAttributeFact, ModuleEdge, ModuleNode, ModuleNodeId, PackageFact, PackageId, ReferenceFact,
    ResolvedImportFact, ReviewChangeset, SourceFile, StableKeyId, StableKeyInterner,
    StringLiteralFact, SymbolFact, SymbolId, TestFact, TsClassFact, TsComponentFact,
};
use crate::path_context::PathContextIndex;
use crate::sdk::facts::{
    CheckedDenseIdIndex, FlowAnswer, FlowSpec, IndexedFactIter, ModuleEdgeAdjacencyIndex,
    SourceFilePathIndex, StringRowIndex,
};
use crate::sdk::policy::{
    EventPattern, FlowQuery, GuardQuery, LifecycleQuery, PolicyResult, PolicyViolation, ReachQuery,
};
use crate::snapshot_protocol::{
    EngineQueryRequest, EngineQueryResponse, SnapshotCallEdge, SnapshotData, SnapshotHeader,
    SnapshotRpcClient,
};

#[derive(Debug, Default)]
struct ThinIndexes {
    file_by_path: OnceLock<SourceFilePathIndex>,
    functions_by_file: OnceLock<DenseFileIndex>,
    package_by_id: OnceLock<CheckedDenseIdIndex>,
    imports_by_file: OnceLock<DenseFileIndex>,
    import_by_id: OnceLock<CheckedDenseIdIndex>,
    resolved_imports_by_file: OnceLock<DenseFileIndex>,
    resolved_import_by_import: OnceLock<CheckedDenseIdIndex>,
    resolved_imports_by_specifier: OnceLock<StringRowIndex>,
    module_node_by_file: OnceLock<DenseIdIndex>,
    module_nodes_by_package: OnceLock<StringRowIndex>,
    module_edges_outgoing: OnceLock<ModuleEdgeAdjacencyIndex>,
    module_edges_incoming: OnceLock<ModuleEdgeAdjacencyIndex>,
    symbols_by_file: OnceLock<DenseFileIndex>,
    symbol_by_id: OnceLock<HashMap<SymbolId, usize>>,
    definitions_by_file: OnceLock<DenseFileIndex>,
    definitions_by_symbol: OnceLock<HashMap<SymbolId, Vec<usize>>>,
    references_by_file: OnceLock<DenseFileIndex>,
    branches_by_file: OnceLock<DenseFileIndex>,
    tests_by_file: OnceLock<DenseFileIndex>,
    related_go_tests: OnceLock<GoRelatedTestsIndex>,
    go_types_by_file: OnceLock<DenseFileIndex>,
    ts_components_by_file: OnceLock<DenseFileIndex>,
    ts_classes_by_file: OnceLock<DenseFileIndex>,
    string_literals_by_file: OnceLock<DenseFileIndex>,
    jsx_attributes_by_file: OnceLock<DenseFileIndex>,
    file_metric_by_file: OnceLock<DenseIdIndex>,
    function_metrics_by_file: OnceLock<DenseFileIndex>,
    function_metric_by_function: OnceLock<DenseIdIndex>,
    complexity_metrics_by_file: OnceLock<DenseFileIndex>,
    complexity_metric_by_function: OnceLock<DenseIdIndex>,
    call_graph: OnceLock<CallGraphIndex>,
    go_types: OnceLock<GoTypesIndex>,
}

/// Read-only fact database backing SDK fact views inside a thin-SDK rule host.
pub struct AnalysisDb {
    files: Vec<SourceFile>,
    has_source_text: bool,
    path_contexts: Option<PathContextIndex>,
    changeset: Option<IndexedChangeset>,
    unavailable_capabilities: BTreeSet<String>,
    packages: Vec<PackageFact>,
    functions: Vec<FunctionFact>,
    file_metrics: Vec<FileMetricFact>,
    function_metrics: Vec<FunctionMetricFact>,
    complexity_metrics: Vec<ComplexityMetricFact>,
    imports: Vec<ImportFact>,
    resolved_imports: Vec<ResolvedImportFact>,
    module_nodes: Vec<ModuleNode>,
    module_edges: Vec<ModuleEdge>,
    stable_keys: StableKeyInterner,
    symbols: Vec<SymbolFact>,
    definitions: Vec<DefinitionFact>,
    references: Vec<ReferenceFact>,
    branches: Vec<BranchObligation>,
    tests: Vec<TestFact>,
    go_types: Vec<GoTypeDeclFact>,
    ts_components: Vec<TsComponentFact>,
    ts_classes: Vec<TsClassFact>,
    string_literals: Vec<StringLiteralFact>,
    jsx_attributes: Vec<JsxAttributeFact>,
    coverage: Vec<CoverageFact>,
    call_graph_edges: Vec<SnapshotCallEdge>,
    call_graph_corrections: CallGraphCorrections,
    go_semantic_functions: Vec<GoSemanticFunctionFact>,
    go_semantic_params: Vec<GoSemanticParamFact>,
    go_semantic_fields: Vec<GoSemanticFieldFact>,
    go_semantic_instantiations: Vec<GoSemanticInstantiationFact>,
    go_semantic_method_sets: Vec<GoSemanticMethodSetFact>,
    go_semantic_implements: Vec<GoSemanticImplementsFact>,
    go_semantic_routes: Vec<GoSemanticRouteFact>,
    go_semantic_route_serves: Vec<GoSemanticRouteServeFact>,
    go_semantic_route_budget_steps: Option<u64>,
    indexes: OnceLock<Box<ThinIndexes>>,
    rpc: Option<Arc<SnapshotRpcClient>>,
}

impl Default for AnalysisDb {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for AnalysisDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalysisDb")
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

impl AnalysisDb {
    #[allow(dead_code, unreachable_pub)]
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            has_source_text: true,
            path_contexts: None,
            changeset: None,
            unavailable_capabilities: BTreeSet::new(),
            packages: Vec::new(),
            functions: Vec::new(),
            file_metrics: Vec::new(),
            function_metrics: Vec::new(),
            complexity_metrics: Vec::new(),
            imports: Vec::new(),
            resolved_imports: Vec::new(),
            module_nodes: Vec::new(),
            module_edges: Vec::new(),
            stable_keys: StableKeyInterner::default(),
            symbols: Vec::new(),
            definitions: Vec::new(),
            references: Vec::new(),
            branches: Vec::new(),
            tests: Vec::new(),
            go_types: Vec::new(),
            ts_components: Vec::new(),
            ts_classes: Vec::new(),
            string_literals: Vec::new(),
            jsx_attributes: Vec::new(),
            coverage: Vec::new(),
            call_graph_edges: Vec::new(),
            call_graph_corrections: CallGraphCorrections::default(),
            go_semantic_functions: Vec::new(),
            go_semantic_params: Vec::new(),
            go_semantic_fields: Vec::new(),
            go_semantic_instantiations: Vec::new(),
            go_semantic_method_sets: Vec::new(),
            go_semantic_implements: Vec::new(),
            go_semantic_routes: Vec::new(),
            go_semantic_route_serves: Vec::new(),
            go_semantic_route_budget_steps: None,
            indexes: OnceLock::new(),
            rpc: None,
        }
    }

    pub(crate) fn from_snapshot_parts(
        header: &SnapshotHeader,
        data: SnapshotData,
        rpc: Option<Arc<SnapshotRpcClient>>,
    ) -> Self {
        let stable_keys = if data.stable_keys.is_empty() {
            StableKeyInterner::default()
        } else {
            StableKeyInterner::from_keys(data.stable_keys)
        };
        Self {
            files: data.files,
            has_source_text: data.has_source_text,
            path_contexts: data.path_contexts,
            changeset: data.changeset.map(IndexedChangeset::new),
            unavailable_capabilities: header.unavailable_capabilities.clone(),
            packages: data.packages,
            functions: data.functions,
            file_metrics: data.file_metrics,
            function_metrics: data.function_metrics,
            complexity_metrics: data.complexity_metrics,
            imports: data.imports,
            resolved_imports: data.resolved_imports,
            module_nodes: data.module_nodes,
            module_edges: data.module_edges,
            stable_keys,
            symbols: data.symbols,
            definitions: data.definitions,
            references: data.references,
            branches: data.branches,
            tests: data.tests,
            go_types: data.go_types,
            ts_components: data.ts_components,
            ts_classes: data.ts_classes,
            string_literals: data.string_literals,
            jsx_attributes: data.jsx_attributes,
            coverage: data.coverage,
            call_graph_edges: data.call_graph_edges,
            call_graph_corrections: data.call_graph_corrections,
            go_semantic_functions: data.go_semantic_functions,
            go_semantic_params: data.go_semantic_params,
            go_semantic_fields: data.go_semantic_fields,
            go_semantic_instantiations: data.go_semantic_instantiations,
            go_semantic_method_sets: data.go_semantic_method_sets,
            go_semantic_implements: data.go_semantic_implements,
            go_semantic_routes: data.go_semantic_routes,
            go_semantic_route_serves: data.go_semantic_route_serves,
            go_semantic_route_budget_steps: header.go_semantic_route_budget_steps,
            indexes: OnceLock::new(),
            rpc,
        }
    }

    fn indexes(&self) -> &ThinIndexes {
        self.indexes.get_or_init(Box::default)
    }

    #[cfg(test)]
    fn invalidate_indexes(&mut self) {
        let _ = self.indexes.take();
    }

    pub(crate) fn files(&self) -> &[SourceFile] {
        &self.files
    }

    pub(crate) fn file_by_path(&self, path: &str) -> Option<&SourceFile> {
        if self.files.is_empty() {
            return None;
        }
        self.indexes()
            .file_by_path
            .get_or_init(|| SourceFilePathIndex::build(&self.files))
            .find(&self.files, path)
    }

    pub(crate) fn source_text_by_path(&self, path: &str) -> Option<&str> {
        if !self.has_source_text {
            return None;
        }
        self.file_by_path(path).map(|file| file.source.as_ref())
    }

    pub(crate) fn file(&self, id: FileId) -> Option<&SourceFile> {
        self.files.get(id.0 as usize).filter(|file| file.id == id)
    }

    pub(crate) fn path_for(&self, file: FileId) -> String {
        self.file(file)
            .map(|file| file.relative_path.clone())
            .unwrap_or_else(|| "<unknown>".to_string())
    }

    pub(crate) fn path_context_related(&self, pair_name: &str, relative_path: &str) -> Vec<String> {
        self.path_contexts
            .as_ref()
            .map(|index| index.related_paths(pair_name, relative_path))
            .unwrap_or_default()
    }

    pub(crate) fn changeset(&self) -> Option<&ReviewChangeset> {
        self.changeset.as_ref().map(IndexedChangeset::changeset)
    }

    pub(crate) fn changed_file_by_path(&self, path: &str) -> Option<&ChangedFile> {
        self.changeset
            .as_ref()
            .and_then(|indexed| indexed.find(path))
    }

    pub(crate) fn capability_available(&self, capability: &str) -> bool {
        !self.unavailable_capabilities.contains(capability)
    }

    pub(crate) fn packages(&self) -> &[PackageFact] {
        &self.packages
    }

    pub(crate) fn package_by_id(&self, id: PackageId) -> Option<&PackageFact> {
        if self.packages.is_empty() {
            return None;
        }
        self.indexes()
            .package_by_id
            .get_or_init(|| {
                CheckedDenseIdIndex::build(self.packages.len(), &self.packages, |fact| {
                    fact.id.raw()
                })
            })
            .get(id.raw(), &self.packages)
    }

    pub(crate) fn functions(&self) -> &[FunctionFact] {
        &self.functions
    }

    pub(crate) fn functions_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &FunctionFact> + '_ {
        self.indexes()
            .functions_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.functions, |fact| Some(fact.file))
            })
            .facts(file, &self.functions)
    }

    pub(crate) fn file_metrics(&self) -> &[FileMetricFact] {
        &self.file_metrics
    }

    pub(crate) fn file_metric_for_file(&self, file: FileId) -> Option<&FileMetricFact> {
        self.indexes()
            .file_metric_by_file
            .get_or_init(|| {
                DenseIdIndex::build(self.files.len(), &self.file_metrics, |metric| {
                    Some(u64::from(metric.file.raw()))
                })
            })
            .get(u64::from(file.raw()), &self.file_metrics)
    }

    pub(crate) fn function_metrics(&self) -> &[FunctionMetricFact] {
        &self.function_metrics
    }

    pub(crate) fn function_metrics_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &FunctionMetricFact> + '_ {
        self.indexes()
            .function_metrics_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.function_metrics, |metric| {
                    Some(metric.file)
                })
            })
            .facts(file, &self.function_metrics)
    }

    pub(crate) fn function_metric_for_function(
        &self,
        function: FunctionId,
    ) -> Option<&FunctionMetricFact> {
        self.indexes()
            .function_metric_by_function
            .get_or_init(|| {
                DenseIdIndex::build_sparse(self.functions.len(), &self.function_metrics, |metric| {
                    Some(metric.function.raw())
                })
            })
            .get(function.raw(), &self.function_metrics)
    }

    pub(crate) fn complexity_metrics(&self) -> &[ComplexityMetricFact] {
        &self.complexity_metrics
    }

    pub(crate) fn complexity_metrics_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &ComplexityMetricFact> + '_ {
        self.indexes()
            .complexity_metrics_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.complexity_metrics, |metric| {
                    Some(metric.file)
                })
            })
            .facts(file, &self.complexity_metrics)
    }

    pub(crate) fn complexity_metric_for_function(
        &self,
        function: FunctionId,
    ) -> Option<&ComplexityMetricFact> {
        self.indexes()
            .complexity_metric_by_function
            .get_or_init(|| {
                DenseIdIndex::build_sparse(
                    self.functions.len(),
                    &self.complexity_metrics,
                    |metric| Some(metric.function.raw()),
                )
            })
            .get(function.raw(), &self.complexity_metrics)
    }

    pub(crate) fn imports(&self) -> &[ImportFact] {
        &self.imports
    }

    pub(crate) fn import_by_id(&self, id: ImportId) -> Option<&ImportFact> {
        if self.imports.is_empty() {
            return None;
        }
        self.indexes()
            .import_by_id
            .get_or_init(|| {
                CheckedDenseIdIndex::build(self.imports.len(), &self.imports, |fact| fact.id.raw())
            })
            .get(id.raw(), &self.imports)
    }

    pub(crate) fn imports_for_file(&self, file: FileId) -> impl Iterator<Item = &ImportFact> + '_ {
        self.indexes()
            .imports_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.imports, |fact| Some(fact.file))
            })
            .facts(file, &self.imports)
    }

    pub(crate) fn resolved_imports(&self) -> &[ResolvedImportFact] {
        &self.resolved_imports
    }

    pub(crate) fn resolved_imports_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &ResolvedImportFact> + '_ {
        self.indexes()
            .resolved_imports_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.resolved_imports, |fact| {
                    Some(fact.from_file)
                })
            })
            .facts(file, &self.resolved_imports)
    }

    pub(crate) fn resolved_import_for_import(
        &self,
        import: ImportId,
    ) -> Option<&ResolvedImportFact> {
        if self.resolved_imports.is_empty() {
            return None;
        }
        self.indexes()
            .resolved_import_by_import
            .get_or_init(|| {
                CheckedDenseIdIndex::build(
                    self.imports.len().max(self.resolved_imports.len()),
                    &self.resolved_imports,
                    |fact| fact.import.raw(),
                )
            })
            .get(import.raw(), &self.resolved_imports)
    }

    pub(crate) fn resolved_imports_by_specifier(
        &self,
        specifier: &str,
    ) -> IndexedFactIter<'_, ResolvedImportFact> {
        if self.resolved_imports.is_empty() || self.imports.is_empty() {
            return IndexedFactIter::Empty;
        }
        self.indexes()
            .resolved_imports_by_specifier
            .get_or_init(|| StringRowIndex::build_resolved_imports_by_specifier(self))
            .rows(specifier, &self.resolved_imports)
    }

    pub(crate) fn module_nodes(&self) -> &[ModuleNode] {
        &self.module_nodes
    }

    pub(crate) fn module_node_for_file(&self, file: FileId) -> Option<&ModuleNode> {
        self.indexes()
            .module_node_by_file
            .get_or_init(|| {
                DenseIdIndex::build(self.files.len(), &self.module_nodes, |node| {
                    node.file.map(|id| u64::from(id.raw()))
                })
            })
            .get(u64::from(file.raw()), &self.module_nodes)
    }

    pub(crate) fn module_nodes_for_package(
        &self,
        package_name: &str,
    ) -> IndexedFactIter<'_, ModuleNode> {
        if self.module_nodes.is_empty() {
            return IndexedFactIter::Empty;
        }
        self.indexes()
            .module_nodes_by_package
            .get_or_init(|| StringRowIndex::build_module_nodes_by_package(self))
            .rows(package_name, &self.module_nodes)
    }

    pub(crate) fn module_edges(&self) -> &[ModuleEdge] {
        &self.module_edges
    }

    pub(crate) fn module_edges_outgoing_index(&self) -> &ModuleEdgeAdjacencyIndex {
        self.indexes().module_edges_outgoing.get_or_init(|| {
            ModuleEdgeAdjacencyIndex::build(self.module_nodes.len(), &self.module_edges, |edge| {
                edge.from
            })
        })
    }

    pub(crate) fn module_edges_outgoing(
        &self,
        node: ModuleNodeId,
    ) -> IndexedFactIter<'_, ModuleEdge> {
        if self.module_edges.is_empty() {
            return IndexedFactIter::Empty;
        }
        self.module_edges_outgoing_index()
            .edges(node, &self.module_edges)
    }

    pub(crate) fn module_edges_incoming(
        &self,
        node: ModuleNodeId,
    ) -> IndexedFactIter<'_, ModuleEdge> {
        if self.module_edges.is_empty() {
            return IndexedFactIter::Empty;
        }
        self.indexes()
            .module_edges_incoming
            .get_or_init(|| {
                ModuleEdgeAdjacencyIndex::build(
                    self.module_nodes.len(),
                    &self.module_edges,
                    |edge| edge.to,
                )
            })
            .edges(node, &self.module_edges)
    }

    pub(crate) fn stable_key_interner(&self) -> StableKeyInterner {
        self.stable_keys.clone()
    }

    pub(crate) fn resolve_stable_key(&self, id: StableKeyId) -> Arc<str> {
        self.stable_keys.resolve(id)
    }

    pub(crate) fn symbols(&self) -> &[SymbolFact] {
        &self.symbols
    }

    pub(crate) fn symbol_by_id(&self, id: SymbolId) -> Option<&SymbolFact> {
        let map = self.indexes().symbol_by_id.get_or_init(|| {
            let mut map = HashMap::with_capacity(self.symbols.len());
            for (index, symbol) in self.symbols.iter().enumerate() {
                map.entry(symbol.id).or_insert(index);
            }
            map
        });
        map.get(&id).and_then(|&index| self.symbols.get(index))
    }

    pub(crate) fn symbols_for_file(&self, file: FileId) -> impl Iterator<Item = &SymbolFact> + '_ {
        self.indexes()
            .symbols_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.symbols, |symbol| symbol.file)
            })
            .facts(file, &self.symbols)
    }

    pub(crate) fn definitions_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &DefinitionFact> + '_ {
        self.indexes()
            .definitions_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.definitions, |definition| {
                    definition.file
                })
            })
            .facts(file, &self.definitions)
    }

    pub(crate) fn definition_for_symbol(&self, symbol: SymbolId) -> Option<&DefinitionFact> {
        let mut definitions = self.definitions_for_symbol(symbol);
        let first = definitions.next();
        first
            .filter(|definition| definition.is_primary)
            .or_else(|| definitions.find(|definition| definition.is_primary))
            .or(first)
    }

    pub(crate) fn definitions_for_symbol(
        &self,
        symbol: SymbolId,
    ) -> impl Iterator<Item = &DefinitionFact> + '_ {
        let map = self.indexes().definitions_by_symbol.get_or_init(|| {
            let mut map = HashMap::<SymbolId, Vec<usize>>::new();
            for (index, definition) in self.definitions.iter().enumerate() {
                map.entry(definition.symbol).or_default().push(index);
            }
            map
        });
        map.get(&symbol)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|&index| self.definitions.get(index))
    }

    pub(crate) fn references(&self) -> &[ReferenceFact] {
        &self.references
    }

    pub(crate) fn references_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &ReferenceFact> + '_ {
        self.indexes()
            .references_by_file
            .get_or_init(|| {
                let interner = &self.stable_keys;
                DenseFileIndex::build_sorted_by(
                    self.files.len(),
                    &self.references,
                    |reference| reference.file,
                    |left, right| compare_references(interner, left, right),
                )
            })
            .facts(file, &self.references)
    }

    pub(crate) fn branches(&self) -> &[BranchObligation] {
        &self.branches
    }

    pub(crate) fn branches_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &BranchObligation> + '_ {
        self.indexes()
            .branches_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.branches, |branch| Some(branch.file))
            })
            .facts(file, &self.branches)
    }

    pub(crate) fn tests(&self) -> &[TestFact] {
        &self.tests
    }

    pub(crate) fn tests_for_file(&self, file: FileId) -> impl Iterator<Item = &TestFact> + '_ {
        self.indexes()
            .tests_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.tests, |test| Some(test.file))
            })
            .facts(file, &self.tests)
    }

    pub(crate) fn related_go_tests_for_file(&self, file: FileId) -> Vec<&TestFact> {
        let Some(source_file) = self.file(file) else {
            return Vec::new();
        };
        if source_file.language != super::Language::Go {
            return Vec::new();
        }
        let source_path = Path::new(&source_file.relative_path);
        if is_go_test_file_path(source_path) {
            return self.tests_for_file(file).collect();
        }
        self.indexes()
            .related_go_tests
            .get_or_init(|| GoRelatedTestsIndex::build(self))
            .related_for_source_file(file, source_path.parent(), &self.tests)
    }

    pub(crate) fn go_types(&self) -> &[GoTypeDeclFact] {
        &self.go_types
    }

    pub(crate) fn go_types_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &GoTypeDeclFact> + '_ {
        self.indexes()
            .go_types_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.go_types, |fact| Some(fact.file))
            })
            .facts(file, &self.go_types)
    }

    pub(crate) fn ts_components(&self) -> &[TsComponentFact] {
        &self.ts_components
    }

    pub(crate) fn ts_components_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &TsComponentFact> + '_ {
        self.indexes()
            .ts_components_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.ts_components, |fact| {
                    Some(fact.file)
                })
            })
            .facts(file, &self.ts_components)
    }

    pub(crate) fn ts_classes(&self) -> &[TsClassFact] {
        &self.ts_classes
    }

    pub(crate) fn ts_classes_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &TsClassFact> + '_ {
        self.indexes()
            .ts_classes_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.ts_classes, |fact| Some(fact.file))
            })
            .facts(file, &self.ts_classes)
    }

    pub(crate) fn string_literals(&self) -> &[StringLiteralFact] {
        &self.string_literals
    }

    pub(crate) fn string_literals_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &StringLiteralFact> + '_ {
        self.indexes()
            .string_literals_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.string_literals, |fact| {
                    Some(fact.file)
                })
            })
            .facts(file, &self.string_literals)
    }

    pub(crate) fn jsx_attributes(&self) -> &[JsxAttributeFact] {
        &self.jsx_attributes
    }

    pub(crate) fn jsx_attributes_for_file(
        &self,
        file: FileId,
    ) -> impl Iterator<Item = &JsxAttributeFact> + '_ {
        self.indexes()
            .jsx_attributes_by_file
            .get_or_init(|| {
                DenseFileIndex::build(self.files.len(), &self.jsx_attributes, |fact| {
                    Some(fact.file)
                })
            })
            .facts(file, &self.jsx_attributes)
    }

    pub(crate) fn coverage(&self) -> &[CoverageFact] {
        &self.coverage
    }

    pub(crate) fn snapshot_call_graph_edges(&self) -> &[SnapshotCallEdge] {
        &self.call_graph_edges
    }

    pub(crate) fn call_graph_corrections(&self) -> &CallGraphCorrections {
        &self.call_graph_corrections
    }

    pub(crate) fn call_graph_index(&self) -> &CallGraphIndex {
        self.indexes()
            .call_graph
            .get_or_init(|| CallGraphIndex::build(self))
    }

    pub(crate) fn go_types_index(&self) -> &GoTypesIndex {
        self.indexes()
            .go_types
            .get_or_init(|| GoTypesIndex::build(self))
    }

    pub(crate) fn go_semantic_functions(&self) -> &[GoSemanticFunctionFact] {
        &self.go_semantic_functions
    }

    pub(crate) fn go_semantic_params(&self) -> &[GoSemanticParamFact] {
        &self.go_semantic_params
    }

    pub(crate) fn go_semantic_fields(&self) -> &[GoSemanticFieldFact] {
        &self.go_semantic_fields
    }

    pub(crate) fn go_semantic_instantiations(&self) -> &[GoSemanticInstantiationFact] {
        &self.go_semantic_instantiations
    }

    pub(crate) fn go_semantic_method_sets(&self) -> &[GoSemanticMethodSetFact] {
        &self.go_semantic_method_sets
    }

    pub(crate) fn go_semantic_implements(&self) -> &[GoSemanticImplementsFact] {
        &self.go_semantic_implements
    }

    pub(crate) fn go_semantic_routes(&self) -> &[GoSemanticRouteFact] {
        &self.go_semantic_routes
    }

    pub(crate) fn go_semantic_route_serves(&self) -> &[GoSemanticRouteServeFact] {
        &self.go_semantic_route_serves
    }

    pub(crate) fn go_semantic_route_budget_steps(&self) -> Option<u64> {
        self.go_semantic_route_budget_steps
    }

    fn query_violations(&self, request: EngineQueryRequest) -> Vec<PolicyViolation> {
        let Some(rpc) = &self.rpc else {
            return Vec::new();
        };
        match rpc.request(request) {
            Ok(EngineQueryResponse::Violations {
                items,
                observed_events,
            }) => {
                super::rule::observe_events(observed_events);
                items
            }
            Ok(_) => panic!("unexpected engine RPC response for violation query"),
            Err(error) => panic!("engine RPC query failed: {error}"),
        }
    }

    pub(crate) fn query_matching_events(&self, query: EventPattern) -> Vec<PolicyViolation> {
        self.query_violations(EngineQueryRequest::EventsMatching(query))
    }

    pub(crate) fn query_forbidden_reachable(&self, query: ReachQuery) -> Vec<PolicyViolation> {
        self.query_violations(EngineQueryRequest::CallsForbiddenReachable(query))
    }

    pub(crate) fn query_missing_guards(&self, query: GuardQuery) -> Vec<PolicyViolation> {
        self.query_violations(EngineQueryRequest::ControlFlowMissingGuard(query))
    }

    pub(crate) fn query_guard_outcomes(&self, query: GuardQuery) -> Vec<PolicyResult> {
        let Some(rpc) = &self.rpc else {
            return Vec::new();
        };
        match rpc.request(EngineQueryRequest::ControlFlowGuardOutcomes(query)) {
            Ok(EngineQueryResponse::Outcomes {
                items,
                observed_events,
            }) => {
                super::rule::observe_events(observed_events);
                items
            }
            Ok(_) => panic!("unexpected engine RPC response for guard_outcomes query"),
            Err(error) => panic!("engine RPC query failed: {error}"),
        }
    }

    pub(crate) fn query_missing_cleanup(&self, query: LifecycleQuery) -> Vec<PolicyViolation> {
        self.query_violations(EngineQueryRequest::ControlFlowMissingCleanup(query))
    }

    pub(crate) fn query_forbidden_flows(&self, query: FlowQuery) -> Vec<PolicyViolation> {
        self.query_violations(EngineQueryRequest::DataFlowForbidden(query))
    }

    pub(crate) fn query_data_flows(&self, spec: &FlowSpec) -> FlowAnswer {
        let Some(rpc) = &self.rpc else {
            return FlowAnswer::default();
        };
        match rpc.request(EngineQueryRequest::DataFlowFlows(spec.clone())) {
            Ok(EngineQueryResponse::Flows { answer }) => answer,
            Ok(_) => panic!("unexpected engine RPC response for data-flow query"),
            Err(error) => panic!("engine RPC query failed: {error}"),
        }
    }
}

#[cfg(test)]
impl AnalysisDb {
    pub(crate) fn add_file(
        &mut self,
        path: std::path::PathBuf,
        relative_path: String,
        source: String,
    ) -> FileId {
        let id = FileId::from_raw(self.files.len() as u32);
        let language = super::Language::from_path(&path);
        let content_hash = crate::internal_core::stable_hash(&[&source]);
        self.files.push(SourceFile::new(
            id,
            path,
            relative_path,
            language,
            Arc::from(source),
            content_hash,
        ));
        self.invalidate_indexes();
        id
    }

    pub(crate) fn push_package(&mut self, mut fact: PackageFact) -> PackageId {
        let id = PackageId::from_raw(self.packages.len() as u64);
        fact.id = id;
        self.packages.push(fact);
        self.invalidate_indexes();
        id
    }

    pub(crate) fn push_function(&mut self, mut fact: FunctionFact) -> FunctionId {
        let id = FunctionId::from_raw(self.functions.len() as u64);
        fact.id = id;
        self.functions.push(fact);
        self.invalidate_indexes();
        id
    }

    pub(crate) fn push_import(&mut self, mut fact: ImportFact) -> super::ImportId {
        let id = super::ImportId::from_raw(self.imports.len() as u64);
        fact.id = id;
        self.imports.push(fact);
        self.invalidate_indexes();
        id
    }

    pub(crate) fn push_branch(&mut self, mut fact: BranchObligation) -> super::BranchId {
        let id = super::BranchId::from_raw(self.branches.len() as u64);
        fact.id = id;
        self.branches.push(fact);
        self.invalidate_indexes();
        id
    }

    pub(crate) fn push_test(&mut self, fact: TestFact) {
        self.tests.push(fact);
        self.invalidate_indexes();
    }

    pub(crate) fn push_ts_component(&mut self, fact: TsComponentFact) {
        self.ts_components.push(fact);
        self.invalidate_indexes();
    }

    pub(crate) fn push_ts_class(&mut self, fact: TsClassFact) {
        self.ts_classes.push(fact);
        self.invalidate_indexes();
    }

    pub(crate) fn push_string_literal(&mut self, fact: StringLiteralFact) {
        self.string_literals.push(fact);
        self.invalidate_indexes();
    }

    pub(crate) fn push_jsx_attribute(&mut self, fact: JsxAttributeFact) {
        self.jsx_attributes.push(fact);
        self.invalidate_indexes();
    }

    pub(crate) fn replace_metric_facts(
        &mut self,
        file_metrics: Vec<FileMetricFact>,
        function_metrics: Vec<FunctionMetricFact>,
        complexity_metrics: Vec<ComplexityMetricFact>,
    ) {
        self.file_metrics = file_metrics;
        self.function_metrics = function_metrics;
        self.complexity_metrics = complexity_metrics;
        self.invalidate_indexes();
    }

    pub(crate) fn replace_module_graph_facts(
        &mut self,
        mut resolved_imports: Vec<ResolvedImportFact>,
        mut module_nodes: Vec<ModuleNode>,
        mut module_edges: Vec<ModuleEdge>,
    ) {
        let resolved_import_ids = resolved_imports
            .iter()
            .enumerate()
            .map(|(index, fact)| (fact.id, super::ResolvedImportId::from_raw(index as u64)))
            .collect::<std::collections::BTreeMap<_, _>>();
        let module_node_ids = module_nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id, super::ModuleNodeId::from_raw(index as u64)))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (index, fact) in resolved_imports.iter_mut().enumerate() {
            fact.id = super::ResolvedImportId::from_raw(index as u64);
            if let Some(target_node) = fact.target_node
                && let Some(remapped) = module_node_ids.get(&target_node)
            {
                fact.target_node = Some(*remapped);
            }
        }
        for (index, node) in module_nodes.iter_mut().enumerate() {
            node.id = super::ModuleNodeId::from_raw(index as u64);
        }
        for (index, edge) in module_edges.iter_mut().enumerate() {
            edge.id = super::ModuleEdgeId::from_raw(index as u64);
            if let Some(remapped) = module_node_ids.get(&edge.from) {
                edge.from = *remapped;
            }
            if let Some(remapped) = module_node_ids.get(&edge.to) {
                edge.to = *remapped;
            }
            if let Some(resolved_import) = edge.resolved_import
                && let Some(remapped) = resolved_import_ids.get(&resolved_import)
            {
                edge.resolved_import = Some(*remapped);
            }
        }
        self.resolved_imports = resolved_imports;
        self.module_nodes = module_nodes;
        self.module_edges = module_edges;
        self.invalidate_indexes();
    }

    pub(crate) fn replace_symbol_graph_facts(
        &mut self,
        symbols: Vec<SymbolFact>,
        definitions: Vec<DefinitionFact>,
        references: Vec<ReferenceFact>,
    ) {
        self.symbols = symbols;
        self.definitions = definitions;
        self.references = references;
        self.invalidate_indexes();
    }

    pub(crate) fn set_changeset(&mut self, changeset: ReviewChangeset) {
        self.changeset = Some(IndexedChangeset::new(changeset));
    }

    pub(crate) fn finish_all_fact_meta_insertions(&mut self) {}
}

#[cfg(test)]
mod lazy_index_tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn related_go_tests_index_builds_lazily_and_resets_on_mutation() {
        let mut db = AnalysisDb::new();
        let go_file = db.add_file(
            PathBuf::from("src/payments/payment.go"),
            "src/payments/payment.go".to_string(),
            "package payments\n".to_string(),
        );
        let go_test = db.add_file(
            PathBuf::from("src/payments/payment_test.go"),
            "src/payments/payment_test.go".to_string(),
            "package payments\n".to_string(),
        );
        let ts_file = db.add_file(
            PathBuf::from("src/web/app.ts"),
            "src/web/app.ts".to_string(),
            "export const ok = true;\n".to_string(),
        );
        db.push_test(TestFact::new(
            go_test,
            None,
            "TestInitial".to_string(),
            super::super::Span::point(go_test, 1, 1),
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        ));

        assert!(db.related_go_tests_for_file(ts_file).is_empty());
        assert!(
            db.related_go_tests_for_file(FileId::from_raw(999))
                .is_empty()
        );
        assert!(db.indexes.get().is_none());

        assert_eq!(
            db.related_go_tests_for_file(go_file)
                .into_iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestInitial"]
        );
        let indexes = db
            .indexes
            .get()
            .expect("index container allocated on first indexed query");
        assert!(indexes.related_go_tests.get().is_some());
        assert!(indexes.tests_by_file.get().is_none());
        assert!(indexes.functions_by_file.get().is_none());
        assert!(indexes.package_by_id.get().is_none());
        assert!(indexes.import_by_id.get().is_none());
        assert!(indexes.resolved_import_by_import.get().is_none());
        assert!(indexes.resolved_imports_by_specifier.get().is_none());
        assert!(indexes.module_nodes_by_package.get().is_none());
        assert!(indexes.module_edges_outgoing.get().is_none());
        assert!(indexes.module_edges_incoming.get().is_none());

        assert_eq!(
            db.related_go_tests_for_file(go_test)
                .into_iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestInitial"]
        );
        assert!(indexes.tests_by_file.get().is_some());

        db.push_test(TestFact::new(
            go_test,
            None,
            "TestAdded".to_string(),
            super::super::Span::point(go_test, 2, 1),
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        ));
        assert!(db.indexes.get().is_none());
        assert_eq!(
            db.related_go_tests_for_file(go_file)
                .into_iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestInitial", "TestAdded"]
        );
    }

    #[test]
    fn module_graph_and_specifier_indexes_build_lazily_and_reset_on_mutation() {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/app.go"),
            "src/app.go".to_string(),
            "package payments\n".to_string(),
        );
        let span = super::super::Span::point(file, 1, 1);
        let pkg = db.push_package(PackageFact::new(
            PackageId::from_raw(0),
            file,
            "payments".to_string(),
            span.clone(),
            super::super::Language::Go,
        ));
        let imp = db.push_import(ImportFact::new(
            ImportId::from_raw(0),
            file,
            None,
            "fmt".to_string(),
            span,
            super::super::Language::Go,
        ));
        db.replace_module_graph_facts(
            vec![ResolvedImportFact::new(
                super::super::ResolvedImportId::from_raw(0),
                imp,
                file,
                Some(ModuleNodeId::from_raw(1)),
                super::super::ResolutionStatus::External,
                super::super::ResolutionPrecision::ExternalPackage,
                None,
            )],
            vec![
                ModuleNode::new(
                    ModuleNodeId::from_raw(0),
                    super::super::ModuleNodeKind::File,
                    "src/app.go".to_string(),
                    Some(file),
                    Some(pkg),
                    Some(super::super::Language::Go),
                ),
                ModuleNode::new(
                    ModuleNodeId::from_raw(1),
                    super::super::ModuleNodeKind::External,
                    "fmt".to_string(),
                    None,
                    None,
                    Some(super::super::Language::Go),
                ),
            ],
            vec![ModuleEdge::new(
                super::super::ModuleEdgeId::from_raw(0),
                ModuleNodeId::from_raw(0),
                ModuleNodeId::from_raw(1),
                Some(imp),
                Some(super::super::ResolvedImportId::from_raw(0)),
                super::super::ModuleEdgeKind::DependsOn,
                super::super::ResolutionStatus::External,
            )],
        );
        assert!(db.indexes.get().is_none());

        assert_eq!(db.resolved_imports_by_specifier("fmt").count(), 1);
        let indexes = db.indexes.get().expect("indexes initialized");
        assert!(indexes.resolved_imports_by_specifier.get().is_some());
        assert!(indexes.import_by_id.get().is_some());
        assert!(indexes.module_edges_outgoing.get().is_none());
        assert!(indexes.module_edges_incoming.get().is_none());
        assert!(indexes.module_nodes_by_package.get().is_none());

        assert_eq!(db.module_nodes_for_package("payments").count(), 1);
        assert_eq!(
            db.module_edges_outgoing(ModuleNodeId::from_raw(0)).count(),
            1
        );
        assert!(indexes.module_edges_incoming.get().is_none());
        assert_eq!(
            db.module_edges_incoming(ModuleNodeId::from_raw(1)).count(),
            1
        );

        db.replace_module_graph_facts(Vec::new(), Vec::new(), Vec::new());
        assert!(db.indexes.get().is_none());
        assert_eq!(db.resolved_imports_by_specifier("fmt").count(), 0);
        assert_eq!(db.module_nodes_for_package("payments").count(), 0);
        assert_eq!(
            db.module_edges_outgoing(ModuleNodeId::from_raw(0)).count(),
            0
        );
        assert_eq!(
            db.module_edges_incoming(ModuleNodeId::from_raw(1)).count(),
            0
        );
        assert!(db.indexes.get().is_none());
    }

    #[test]
    fn file_lookup_verifies_matching_file_id_for_defense_in_depth() {
        let mut db = AnalysisDb::new();
        db.files = vec![SourceFile::new_thin(
            FileId::from_raw(2),
            Path::new("/repo/src/c.go").to_path_buf(),
            "src/c.go".to_string(),
            super::super::Language::Go,
            Arc::from("package c\n"),
            "h-c".to_string(),
        )];
        assert!(db.file(FileId::from_raw(0)).is_none());
        assert!(db.file(FileId::from_raw(2)).is_none());
        assert_eq!(db.path_for(FileId::from_raw(0)), "<unknown>");

        db.files = vec![
            SourceFile::new_thin(
                FileId::from_raw(0),
                Path::new("/repo/src/a.go").to_path_buf(),
                "src/a.go".to_string(),
                super::super::Language::Go,
                Arc::from(""),
                "h-a".to_string(),
            ),
            SourceFile::new_thin(
                FileId::from_raw(1),
                Path::new("/repo/src/b.go").to_path_buf(),
                "src/b.go".to_string(),
                super::super::Language::Go,
                Arc::from(""),
                "h-b".to_string(),
            ),
            SourceFile::new_thin(
                FileId::from_raw(2),
                Path::new("/repo/src/c.go").to_path_buf(),
                "src/c.go".to_string(),
                super::super::Language::Go,
                Arc::from("package c\n"),
                "h-c".to_string(),
            ),
        ];
        assert_eq!(
            db.file(FileId::from_raw(0))
                .map(|file| file.relative_path.as_str()),
            Some("src/a.go")
        );
        assert_eq!(
            db.file(FileId::from_raw(2))
                .map(|file| file.relative_path.as_str()),
            Some("src/c.go")
        );
        assert_eq!(db.path_for(FileId::from_raw(0)), "src/a.go");
        assert_eq!(db.path_for(FileId::from_raw(2)), "src/c.go");
    }
}
