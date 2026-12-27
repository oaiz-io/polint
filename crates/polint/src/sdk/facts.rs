//! Typed fact views used by macro-derived rules.
//!
//! A rule requests facts by accepting these view types as parameters. The
//! `#[polint::rule]` macro derives capabilities from the view types and builds
//! the matching views at runtime.

use crate::core::symbol_query;
use crate::core::{
    AnalysisDb, BranchObligation, ChangeStatus, ChangedFile, ComplexityMetricFact, CoverageFact,
    DefinitionFact, FileId, FileMetricFact, FunctionFact, FunctionId, FunctionMetricFact,
    GoTypeDeclFact, ImportFact, ImportId, JsxAttributeFact, Language, ModuleEdge, ModuleNode,
    ModuleNodeId, PackageFact, ReferenceFact, ResolutionStatus, ResolvedImportFact,
    ReviewChangeset, RuleOptions, SourceFile, StringLiteralFact, SymbolFact, SymbolId, SymbolKind,
    SymbolResolutionStatus, TestFact, TsClassFact, TsComponentFact,
};
use crate::sdk::policy::{
    EventPattern, FlowQuery, GuardQuery, LifecycleQuery, PolicyResult, PolicyViolation, ReachQuery,
};

/// Public source-file view. Requesting this view maps to the `syntax` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct SourceFiles<'a> {
    db: &'a AnalysisDb,
}

impl<'a> SourceFiles<'a> {
    /// Returns all analyzed source files in deterministic database order.
    pub fn all(self) -> &'a [SourceFile] {
        self.db.files()
    }

    /// Iterates all analyzed source files in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, SourceFile> {
        self.db.files().iter()
    }

    /// Iterates analyzed source files in `options`'s path scope (`files`,
    /// `allow_files`, and exact-path `allow`) in deterministic database order.
    ///
    /// Equivalent to filtering [`Self::iter`] with
    /// [`crate::sdk::scope::file_in_scope`]. The returned iterator does not
    /// keep `options` borrowed, so `for file in files.in_scope(ctx.options())`
    /// can call `ctx.report(...)` inside the loop body.
    ///
    /// Cross-file rules that need out-of-scope sibling files should keep using
    /// [`Self::iter`] or [`Self::all`], and rules whose `allow` list holds
    /// non-path values (such as literal allowlists) should use
    /// [`Self::matching_globs`] instead.
    pub fn in_scope(self, options: &RuleOptions) -> impl Iterator<Item = &'a SourceFile> + use<'a> {
        let scope = crate::sdk::scope::CompiledRuleScope::from_options(options);
        self.db
            .files()
            .iter()
            .filter(move |file| scope.in_scope(file.relative_path.as_str()))
    }

    /// Iterates analyzed source files matching `options`'s `files` and
    /// `allow_files` globs (without consulting `options.allow`) in
    /// deterministic database order.
    ///
    /// Equivalent to filtering [`Self::iter`] with
    /// [`crate::sdk::scope::file_matches_globs`]. The returned iterator does
    /// not keep `options` borrowed, so
    /// `for file in files.matching_globs(ctx.options())` can call
    /// `ctx.report(...)` inside the loop body.
    pub fn matching_globs(
        self,
        options: &RuleOptions,
    ) -> impl Iterator<Item = &'a SourceFile> + use<'a> {
        let scope = crate::sdk::scope::CompiledRuleScope::globs_from_options(options);
        self.db
            .files()
            .iter()
            .filter(move |file| scope.matches_globs(file.relative_path.as_str()))
    }

    /// Returns the source file for a stable file ID.
    pub fn get(self, file: FileId) -> Option<&'a SourceFile> {
        self.db.file(file)
    }

    /// Returns the loaded source file for an exact repo-relative, `/`-normalized path.
    ///
    /// Uses binary search over already-sorted file tables (or a lazily built
    /// ordered index when the database files are unsorted) without changing
    /// [`Self::iter`] order.
    pub fn by_path(&self, path: &str) -> Option<&'a SourceFile> {
        self.db.file_by_path(path)
    }

    /// Returns the language for a stable file ID.
    pub fn language(self, file: FileId) -> Option<Language> {
        self.get(file).map(|source| source.language)
    }

    /// Returns a display path for a file ID, or `<unknown>` if missing.
    pub fn path_for(self, file: FileId) -> String {
        self.db.path_for(file)
    }
}

/// Package fact view. Requesting this view maps to the `syntax` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Packages<'a> {
    db: &'a AnalysisDb,
}

impl<'a> Packages<'a> {
    /// Returns all package facts in deterministic database order.
    pub fn all(self) -> &'a [PackageFact] {
        self.db.packages()
    }

    /// Iterates all package facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, PackageFact> {
        self.db.packages().iter()
    }
}

/// Function fact view. Requesting this view maps to the `syntax` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Functions<'a> {
    db: &'a AnalysisDb,
}

impl<'a> Functions<'a> {
    /// Returns all function facts in deterministic database order.
    pub fn all(self) -> &'a [FunctionFact] {
        self.db.functions()
    }

    /// Iterates all function facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, FunctionFact> {
        self.db.functions().iter()
    }

    /// Returns function facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a FunctionFact> {
        self.db.functions_for_file(file)
    }
}

/// Source-file metric view. Requesting this view maps to the `file_metrics` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct FileMetrics<'a> {
    db: &'a AnalysisDb,
}

impl<'a> FileMetrics<'a> {
    /// Returns all derived file metrics in deterministic database order.
    pub fn all(self) -> &'a [FileMetricFact] {
        self.db.file_metrics()
    }

    /// Iterates all derived file metrics in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, FileMetricFact> {
        self.db.file_metrics().iter()
    }

    /// Returns derived metrics for one source file.
    pub fn get(self, file: FileId) -> Option<&'a FileMetricFact> {
        self.db.file_metric_for_file(file)
    }

    /// Returns file metrics for one language.
    pub fn for_language(self, language: Language) -> impl Iterator<Item = &'a FileMetricFact> {
        self.db
            .file_metrics()
            .iter()
            .filter(move |metric| metric.language == language)
    }

    /// Iterates files whose total line count is greater than `max`.
    pub fn over_line_count(self, max: u32) -> impl Iterator<Item = &'a FileMetricFact> {
        self.db
            .file_metrics()
            .iter()
            .filter(move |metric| metric.line_count > max)
    }

    /// Iterates files whose byte count is greater than `max`.
    pub fn over_byte_count(self, max: u32) -> impl Iterator<Item = &'a FileMetricFact> {
        self.db
            .file_metrics()
            .iter()
            .filter(move |metric| metric.byte_count > max)
    }

    /// Iterates files whose derived function count is greater than `max`.
    pub fn over_function_count(self, max: u32) -> impl Iterator<Item = &'a FileMetricFact> {
        self.db
            .file_metrics()
            .iter()
            .filter(move |metric| metric.function_count > max)
    }
}

/// Function-size metric view. Requesting this view maps to the `function_metrics` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct FunctionMetrics<'a> {
    db: &'a AnalysisDb,
}

impl<'a> FunctionMetrics<'a> {
    /// Returns all derived function-size metrics in deterministic database order.
    pub fn all(self) -> &'a [FunctionMetricFact] {
        self.db.function_metrics()
    }

    /// Iterates all derived function-size metrics in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, FunctionMetricFact> {
        self.db.function_metrics().iter()
    }

    /// Returns function-size metrics for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a FunctionMetricFact> {
        self.db.function_metrics_for_file(file)
    }

    /// Returns function-size metrics for one function.
    pub fn get(self, function: FunctionId) -> Option<&'a FunctionMetricFact> {
        self.db.function_metric_for_function(function)
    }

    /// Iterates functions whose total line count is greater than `max`.
    pub fn over_line_count(self, max: u32) -> impl Iterator<Item = &'a FunctionMetricFact> {
        self.db
            .function_metrics()
            .iter()
            .filter(move |metric| metric.line_count > max)
    }

    /// Iterates functions whose byte count is greater than `max`.
    pub fn over_byte_count(self, max: u32) -> impl Iterator<Item = &'a FunctionMetricFact> {
        self.db
            .function_metrics()
            .iter()
            .filter(move |metric| metric.byte_count > max)
    }
}

/// Complexity metric view. Requesting this view maps to the `complexity_metrics` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ComplexityMetrics<'a> {
    db: &'a AnalysisDb,
}

impl<'a> ComplexityMetrics<'a> {
    /// Returns all derived complexity metrics in deterministic database order.
    pub fn all(self) -> &'a [ComplexityMetricFact] {
        self.db.complexity_metrics()
    }

    /// Iterates all derived complexity metrics in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, ComplexityMetricFact> {
        self.db.complexity_metrics().iter()
    }

    /// Returns complexity metrics for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a ComplexityMetricFact> {
        self.db.complexity_metrics_for_file(file)
    }

    /// Returns complexity metrics for one function.
    pub fn get(self, function: FunctionId) -> Option<&'a ComplexityMetricFact> {
        self.db.complexity_metric_for_function(function)
    }

    /// Iterates functions whose cyclomatic complexity is greater than `max`.
    pub fn over(self, max: u32) -> impl Iterator<Item = &'a ComplexityMetricFact> {
        self.db
            .complexity_metrics()
            .iter()
            .filter(move |metric| metric.cyclomatic_complexity > max)
    }

    /// Alias for [`ComplexityMetrics::over`] that names the threshold explicitly.
    pub fn over_complexity(self, max: u32) -> impl Iterator<Item = &'a ComplexityMetricFact> {
        self.over(max)
    }
}

/// Import fact view. Requesting this view maps to the `imports` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Imports<'a> {
    db: &'a AnalysisDb,
}

impl<'a> Imports<'a> {
    /// Returns all import facts in deterministic database order.
    pub fn all(self) -> &'a [ImportFact] {
        self.db.imports()
    }

    /// Iterates all import facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, ImportFact> {
        self.db.imports().iter()
    }

    /// Returns import facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a ImportFact> {
        self.db.imports_for_file(file)
    }

    /// Returns syntactic import graph edges as `(source file, import)` pairs.
    pub fn edges(self) -> impl Iterator<Item = (&'a SourceFile, &'a ImportFact)> {
        self.db
            .imports()
            .iter()
            .filter_map(move |import| self.db.file(import.file).map(|file| (file, import)))
    }
}

/// Resolved import fact view. Requesting this view maps to the `resolved_imports` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ResolvedImports<'a> {
    db: &'a AnalysisDb,
}

impl<'a> ResolvedImports<'a> {
    /// Returns all resolved import facts in deterministic database order.
    pub fn all(self) -> &'a [ResolvedImportFact] {
        self.db.resolved_imports()
    }

    /// Iterates all resolved import facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, ResolvedImportFact> {
        self.db.resolved_imports().iter()
    }

    /// Returns resolved import facts for a source file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a ResolvedImportFact> {
        self.db.resolved_imports_for_file(file)
    }

    /// Returns resolved imports for a source file.
    pub fn resolved_for_file(self, file: FileId) -> impl Iterator<Item = &'a ResolvedImportFact> {
        self.for_file(file)
            .filter(|resolved| resolved.status == ResolutionStatus::Resolved)
    }

    /// Returns resolved import facts whose syntactic import path exactly matches `specifier`.
    pub fn by_specifier(self, specifier: &str) -> impl Iterator<Item = &'a ResolvedImportFact> {
        self.db.resolved_imports_by_specifier(specifier)
    }

    /// Returns imports that could not be resolved to a target.
    pub fn unresolved(self) -> impl Iterator<Item = &'a ResolvedImportFact> {
        self.db
            .resolved_imports()
            .iter()
            .filter(|resolved| resolved.status == ResolutionStatus::Unresolved)
    }

    /// Returns imports whose target is dynamic.
    pub fn dynamic(self) -> impl Iterator<Item = &'a ResolvedImportFact> {
        self.db
            .resolved_imports()
            .iter()
            .filter(|resolved| resolved.status == ResolutionStatus::Dynamic)
    }

    /// Returns imports whose language or import form is unsupported.
    pub fn unsupported(self) -> impl Iterator<Item = &'a ResolvedImportFact> {
        self.db
            .resolved_imports()
            .iter()
            .filter(|resolved| resolved.status == ResolutionStatus::Unsupported)
    }

    /// Returns setup-missing, dynamic, unsupported, or unresolved imports for a source file.
    pub fn unresolved_for_file(self, file: FileId) -> impl Iterator<Item = &'a ResolvedImportFact> {
        self.for_file(file).filter(|resolved| {
            matches!(
                resolved.status,
                ResolutionStatus::Unresolved
                    | ResolutionStatus::SetupMissing
                    | ResolutionStatus::Dynamic
                    | ResolutionStatus::Unsupported
            )
        })
    }

    /// Returns the resolved import record for a syntactic import ID.
    pub fn for_import(self, import: ImportId) -> Option<&'a ResolvedImportFact> {
        self.db.resolved_import_for_import(import)
    }
}

/// Module relationship graph fact view. Requesting this view maps to the `module_graph` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ModuleGraphFacts<'a> {
    db: &'a AnalysisDb,
}

impl<'a> ModuleGraphFacts<'a> {
    /// Returns all module graph nodes in deterministic database order.
    pub fn nodes(self) -> &'a [ModuleNode] {
        self.db.module_nodes()
    }

    /// Returns all module graph edges in deterministic database order.
    pub fn edges(self) -> &'a [ModuleEdge] {
        self.db.module_edges()
    }

    /// Returns the first file node for a source file ID, if one exists.
    pub fn node_for_file(self, file: FileId) -> Option<ModuleNodeId> {
        self.db.module_node_for_file(file).map(|node| node.id)
    }

    /// Returns graph nodes attached to a package name or label.
    pub fn nodes_for_package(self, package_name: &str) -> impl Iterator<Item = &'a ModuleNode> {
        self.db.module_nodes_for_package(package_name)
    }

    /// Returns outgoing graph edges from the first file node for a source file.
    pub fn edges_from_file(self, file: FileId) -> impl Iterator<Item = &'a ModuleEdge> {
        match self.node_for_file(file) {
            Some(node) => self.db.module_edges_outgoing(node),
            None => IndexedFactIter::Empty,
        }
    }

    /// Returns graph edges from one file node to another, if both files are present in the graph.
    pub fn imports_between(self, from: FileId, to: FileId) -> impl Iterator<Item = &'a ModuleEdge> {
        let from_node = self.node_for_file(from);
        let to_node = self.node_for_file(to);
        let outgoing = match (from_node, to_node) {
            (Some(from_node), Some(_)) => self.db.module_edges_outgoing(from_node),
            _ => IndexedFactIter::Empty,
        };
        outgoing.filter(move |edge| to_node.is_some_and(|target| edge.to == target))
    }

    /// Returns outgoing graph edges for a node without cloning facts.
    pub fn outgoing(self, node: ModuleNodeId) -> impl Iterator<Item = &'a ModuleEdge> {
        self.db.module_edges_outgoing(node)
    }

    /// Returns incoming graph edges for a node without cloning facts.
    pub fn incoming(self, node: ModuleNodeId) -> impl Iterator<Item = &'a ModuleEdge> {
        self.db.module_edges_incoming(node)
    }

    /// Returns the resolution status attached to a dependency edge.
    pub fn dependency_status(self, edge: &ModuleEdge) -> ResolutionStatus {
        edge.status
    }

    /// Computes deterministic breadth-first reachability over resolved or external edges.
    pub fn reachable_from(self, node: ModuleNodeId) -> Vec<ModuleNodeId> {
        let edges = self.db.module_edges();
        if edges.is_empty() {
            return Vec::new();
        }
        let outgoing = self.db.module_edges_outgoing_index();
        if let Some(domain_len) = outgoing.dense_endpoint_len() {
            let Ok(start_idx) = usize::try_from(node.raw()) else {
                return Vec::new();
            };
            if start_idx >= domain_len {
                return Vec::new();
            }
            let mut visited = vec![0u64; domain_len.div_ceil(64)];
            let mut queue = std::collections::VecDeque::new();
            let mut reachable = Vec::new();

            visited[start_idx >> 6] |= 1u64 << (start_idx & 63);
            queue.push_back(node);

            while let Some(current) = queue.pop_front() {
                for &edge_idx in outgoing.edge_indices_for(current) {
                    let Some(edge) = edges.get(edge_idx) else {
                        continue;
                    };
                    if !matches!(
                        edge.status,
                        ResolutionStatus::Resolved | ResolutionStatus::External
                    ) {
                        continue;
                    }
                    let to_idx = edge.to.raw() as usize;
                    let word = to_idx >> 6;
                    let mask = 1u64 << (to_idx & 63);
                    if visited[word] & mask == 0 {
                        visited[word] |= mask;
                        reachable.push(edge.to);
                        queue.push_back(edge.to);
                    }
                }
            }
            return reachable;
        }

        let mut seen: foldhash::HashSet<ModuleNodeId> = Default::default();
        let mut queue = std::collections::VecDeque::new();
        let mut reachable = Vec::new();

        seen.insert(node);
        queue.push_back(node);

        while let Some(current) = queue.pop_front() {
            for &edge_idx in outgoing.edge_indices_for(current) {
                let Some(edge) = edges.get(edge_idx) else {
                    continue;
                };
                if !matches!(
                    edge.status,
                    ResolutionStatus::Resolved | ResolutionStatus::External
                ) {
                    continue;
                }
                if seen.insert(edge.to) {
                    reachable.push(edge.to);
                    queue.push_back(edge.to);
                }
            }
        }

        reachable
    }
}

/// Symbol and definition fact view. Requesting this view maps to the `symbols` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Symbols<'a> {
    db: &'a AnalysisDb,
}

impl<'a> Symbols<'a> {
    /// Returns all symbol facts in deterministic database order.
    pub fn all(self) -> &'a [SymbolFact] {
        self.db.symbols()
    }

    /// Iterates all symbol facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, SymbolFact> {
        self.db.symbols().iter()
    }

    /// Returns a symbol fact for a stable symbol ID.
    pub fn get(self, symbol: SymbolId) -> Option<&'a SymbolFact> {
        self.db.symbol_by_id(symbol)
    }

    /// Resolves a symbol's stable identity text.
    pub fn stable_key(self, symbol: &SymbolFact) -> std::sync::Arc<str> {
        self.db.resolve_stable_key(symbol.stable_key)
    }

    /// Resolves a definition's stable identity text.
    pub fn definition_stable_key(self, definition: &DefinitionFact) -> std::sync::Arc<str> {
        self.db.resolve_stable_key(definition.stable_key)
    }

    /// Returns symbol facts for one source file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a SymbolFact> {
        self.db.symbols_for_file(file)
    }

    /// Returns symbol facts with the exact public name.
    pub fn by_name(self, name: &str) -> impl Iterator<Item = &'a SymbolFact> {
        symbol_query::symbols_by_name(self.db.symbols(), name)
    }

    /// Returns symbol facts of a specific public symbol kind.
    pub fn by_kind(self, kind: SymbolKind) -> impl Iterator<Item = &'a SymbolFact> {
        self.db
            .symbols()
            .iter()
            .filter(move |symbol| symbol.kind == kind)
    }

    /// Returns exported symbols with the exact public name.
    pub fn exported_by_name(self, name: &str) -> impl Iterator<Item = &'a SymbolFact> {
        self.db
            .symbols()
            .iter()
            .filter(move |symbol| symbol.is_exported && symbol.name == name)
    }

    /// Returns definitions whose primary location is in a source file.
    pub fn definitions_in_file(self, file: FileId) -> impl Iterator<Item = &'a DefinitionFact> {
        self.db.definitions_for_file(file)
    }

    /// Returns the primary definition for a symbol, if one is known.
    pub fn definition(self, symbol: SymbolId) -> Option<&'a DefinitionFact> {
        self.db.definition_for_symbol(symbol)
    }

    /// Returns all definitions for a symbol, including declaration-merged definitions.
    pub fn definitions(self, symbol: SymbolId) -> impl Iterator<Item = &'a DefinitionFact> {
        self.db.definitions_for_symbol(symbol)
    }

    /// Returns exported symbols without cloning facts.
    pub fn exported(self) -> impl Iterator<Item = &'a SymbolFact> {
        self.db.symbols().iter().filter(|symbol| symbol.is_exported)
    }
}

/// Reference fact view. Requesting this view maps to the `references` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct References<'a> {
    db: &'a AnalysisDb,
}

impl<'a> References<'a> {
    /// Returns all reference facts in deterministic database order.
    pub fn all(self) -> &'a [ReferenceFact] {
        self.db.references()
    }

    /// Iterates all reference facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, ReferenceFact> {
        self.db.references().iter()
    }

    /// Resolves a reference's stable identity text.
    pub fn stable_key(self, reference: &ReferenceFact) -> std::sync::Arc<str> {
        self.db.resolve_stable_key(reference.stable_key)
    }

    /// Returns resolved references to a symbol without cloning facts.
    pub fn to(self, symbol: SymbolId) -> impl Iterator<Item = &'a ReferenceFact> {
        symbol_query::references_to_symbol(self.db.references(), symbol)
    }

    /// Returns references in one source file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a ReferenceFact> {
        self.db.references_for_file(file)
    }

    /// Returns references explicitly marked unresolved.
    pub fn unresolved(self) -> impl Iterator<Item = &'a ReferenceFact> {
        symbol_query::unresolved_references(self.db.references(), &self.db.stable_key_interner())
    }

    /// Returns references explicitly marked ambiguous.
    pub fn ambiguous(self) -> impl Iterator<Item = &'a ReferenceFact> {
        symbol_query::ambiguous_references(self.db.references(), &self.db.stable_key_interner())
    }

    /// Returns references explicitly resolved to one target.
    pub fn resolved(self) -> impl Iterator<Item = &'a ReferenceFact> {
        self.db
            .references()
            .iter()
            .filter(|reference| reference.status == SymbolResolutionStatus::Resolved)
    }

    /// Returns references with the exact public name.
    pub fn by_name(self, name: &str) -> impl Iterator<Item = &'a ReferenceFact> {
        self.db
            .references()
            .iter()
            .filter(move |reference| reference.name == name)
    }

    /// Returns references resolved to any symbol yielded by `symbols`.
    pub fn to_any<I>(self, symbols: I) -> impl Iterator<Item = &'a ReferenceFact>
    where
        I: IntoIterator<Item = &'a SymbolFact>,
    {
        let targets = symbols
            .into_iter()
            .map(|symbol| symbol.id)
            .collect::<std::collections::BTreeSet<_>>();
        self.db.references().iter().filter(move |reference| {
            reference
                .target
                .is_some_and(|target| targets.contains(&target))
        })
    }

    /// Returns unresolved references with the exact public name.
    pub fn unresolved_by_name(self, name: &str) -> impl Iterator<Item = &'a ReferenceFact> {
        self.unresolved()
            .filter(move |reference| reference.name == name)
    }
}

/// Branch obligation fact view. Requesting this view maps to the `branch_obligations` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct BranchObligations<'a> {
    db: &'a AnalysisDb,
}

impl<'a> BranchObligations<'a> {
    /// Returns all branch obligations in deterministic database order.
    pub fn all(self) -> &'a [BranchObligation] {
        self.db.branches()
    }

    /// Iterates all branch obligations in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, BranchObligation> {
        self.db.branches().iter()
    }

    /// Returns branch obligations for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a BranchObligation> {
        self.db.branches_for_file(file)
    }

    /// Returns branch obligations for a function without cloning facts.
    pub fn for_function(self, function: FunctionId) -> impl Iterator<Item = &'a BranchObligation> {
        self.db
            .branches()
            .iter()
            .filter(move |branch| branch.function == Some(function))
    }
}

/// Go test fact view. Requesting this view maps to the `go_tests` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct GoTests<'a> {
    db: &'a AnalysisDb,
}

impl<'a> GoTests<'a> {
    /// Returns all Go test facts in deterministic database order.
    pub fn all(self) -> &'a [TestFact] {
        self.db.tests()
    }

    /// Iterates all Go test facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, TestFact> {
        self.db.tests().iter()
    }

    /// Returns Go test facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a TestFact> {
        self.db.tests_for_file(file)
    }

    /// Returns Go tests related to a source file.
    pub fn related_for_file(self, file: FileId) -> Vec<&'a TestFact> {
        self.db.related_go_tests_for_file(file)
    }
}

/// Go structural type fact view. Requesting this view maps to the `syntax` capability.
///
/// Exposes typed Go declarations (`type X struct|interface|...`, aliases, grouped and
/// function-local specs) plus anonymous `struct { ... }` occurrences so rules can stop
/// re-parsing Go source with regexes and brace matching. See `docs/facts/go-types.md`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct GoTypeDecls<'a> {
    db: &'a AnalysisDb,
}

impl<'a> GoTypeDecls<'a> {
    /// Returns all Go structural type facts in deterministic database order.
    pub fn all(self) -> &'a [GoTypeDeclFact] {
        self.db.go_types()
    }

    /// Iterates all Go structural type facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, GoTypeDeclFact> {
        self.db.go_types().iter()
    }

    /// Returns Go structural type facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a GoTypeDeclFact> {
        self.db.go_types_for_file(file)
    }
}

/// TS/JS component fact view. Requesting this view maps to the `ts_components` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct TsComponents<'a> {
    db: &'a AnalysisDb,
}

impl<'a> TsComponents<'a> {
    /// Returns all component facts in deterministic database order.
    pub fn all(self) -> &'a [TsComponentFact] {
        self.db.ts_components()
    }

    /// Iterates all component facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, TsComponentFact> {
        self.db.ts_components().iter()
    }

    /// Returns component facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a TsComponentFact> {
        self.db.ts_components_for_file(file)
    }
}

/// TS/JS class fact view. Requesting this view maps to the `ts_classes` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct TsClasses<'a> {
    db: &'a AnalysisDb,
}

impl<'a> TsClasses<'a> {
    /// Returns all class facts in deterministic database order.
    pub fn all(self) -> &'a [TsClassFact] {
        self.db.ts_classes()
    }

    /// Iterates all class facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, TsClassFact> {
        self.db.ts_classes().iter()
    }

    /// Returns class facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a TsClassFact> {
        self.db.ts_classes_for_file(file)
    }
}

/// String-literal fact view. Requesting this view maps to the `string_literals` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct StringLiterals<'a> {
    db: &'a AnalysisDb,
}

impl<'a> StringLiterals<'a> {
    /// Returns all string literal facts in deterministic database order.
    pub fn all(self) -> &'a [StringLiteralFact] {
        self.db.string_literals()
    }

    /// Iterates all string literal facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, StringLiteralFact> {
        self.db.string_literals().iter()
    }

    /// Returns string literal facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a StringLiteralFact> {
        self.db.string_literals_for_file(file)
    }
}

/// JSX attribute fact view. Requesting this view maps to the `jsx_attributes` capability.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct JsxAttributes<'a> {
    db: &'a AnalysisDb,
}

impl<'a> JsxAttributes<'a> {
    /// Returns all JSX attribute facts in deterministic database order.
    pub fn all(self) -> &'a [JsxAttributeFact] {
        self.db.jsx_attributes()
    }

    /// Iterates all JSX attribute facts in deterministic database order.
    pub fn iter(self) -> std::slice::Iter<'a, JsxAttributeFact> {
        self.db.jsx_attributes().iter()
    }

    /// Returns JSX attribute facts for a file without cloning facts.
    pub fn for_file(self, file: FileId) -> impl Iterator<Item = &'a JsxAttributeFact> {
        self.db.jsx_attributes_for_file(file)
    }
}

/// Reserved CFG fact view. Requesting this view currently maps to unsupported `cfg`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Cfg<'a> {
    _db: &'a AnalysisDb,
}

pub use super::call_graph::{
    CallEdgeAlgorithm, CallEdgePrecision, CallGraph, CallGraphCallee, CallGraphEdge,
    CallGraphReach, CallGraphWalk,
};
pub use super::dataflow::{
    Flow, FlowAnswer, FlowPrecision, FlowSink, FlowSource, FlowSpec, FlowStep, FlowUnknown,
    FlowValueKind,
};
pub use super::go_types::{
    GoField, GoFunctionType, GoGenericTarget, GoImplementation, GoInstantiation, GoParameter,
    GoTypes,
};
pub use super::routes::{Route, RouteFunction, RouteFunctionKind, RouteTransport, Routes};

/// Preview event policy view. Requesting this view maps to lightweight `events`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Events<'a> {
    db: &'a AnalysisDb,
}

impl<'a> Events<'a> {
    /// Finds events matching `query`.
    ///
    /// Supports call-event matching over syntax-derived function calls, upgrading
    /// to the resolved call edges the `CallGraph` view serves when another
    /// requested capability already builds them. Other event kinds remain
    /// preview vocabulary until backed facts land.
    pub fn matching(self, query: EventPattern) -> Vec<PolicyViolation> {
        #[cfg(feature = "engine")]
        {
            crate::policy_queries::matching_events(self.db, query)
        }
        #[cfg(not(feature = "engine"))]
        {
            self.db.query_matching_events(query)
        }
    }
}

/// Preview calls policy view. Requesting this view maps to provider-backed `calls`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Calls<'a> {
    db: &'a AnalysisDb,
}

impl<'a> Calls<'a> {
    /// Finds forbidden reachable calls described by `query`.
    ///
    /// Answers bounded reachability over the call edges the `CallGraph` view
    /// serves and the reachability roots, without exposing raw internals.
    pub fn forbidden_reachable(self, query: ReachQuery) -> Vec<PolicyViolation> {
        #[cfg(feature = "engine")]
        {
            crate::policy_queries::forbidden_reachable(self.db, query)
        }
        #[cfg(not(feature = "engine"))]
        {
            self.db.query_forbidden_reachable(query)
        }
    }
}

/// Preview control-flow policy view. Requesting this view maps to `control_flow`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ControlFlow<'a> {
    db: &'a AnalysisDb,
}

impl<'a> ControlFlow<'a> {
    /// Finds events missing a required guard.
    ///
    /// Supports same-function call-event guard checks over the resolved call
    /// edges and CFG-backed operation order, with MIR/source
    /// ordering as fallback when CFG facts are absent. Other event families
    /// remain preview vocabulary until backed facts land.
    pub fn missing_guard(self, query: GuardQuery) -> Vec<PolicyViolation> {
        #[cfg(feature = "engine")]
        {
            crate::policy_queries::missing_guards(self.db, query)
        }
        #[cfg(not(feature = "engine"))]
        {
            self.db.query_missing_guards(query)
        }
    }

    /// Decides, per protected operation, whether a required guard covers it.
    ///
    /// Unlike [`ControlFlow::missing_guard`], every matched operation produces
    /// a [`PolicyResult`], so "proved covered", "refuted", and "could not
    /// decide" are separate answers instead of presence or absence in a list.
    ///
    /// The decision is same-function and covers one guard call and one
    /// protected call. With `require_checked_error` the guard's returned error
    /// must also be tested by a nil-comparison branch that dominates the
    /// operation, on an error edge that cannot reach it. See
    /// `docs/facts/control-flow.md` for the reason vocabulary and the
    /// documented limits.
    pub fn guard_outcomes(self, query: GuardQuery) -> Vec<PolicyResult> {
        #[cfg(feature = "engine")]
        {
            crate::policy_queries::guard_outcomes(self.db, query)
        }
        #[cfg(not(feature = "engine"))]
        {
            self.db.query_guard_outcomes(query)
        }
    }

    /// Finds lifecycle starts missing required cleanup.
    ///
    /// Supports same-function call-event lifecycle checks over the resolved
    /// call edges and CFG-backed operation order, with MIR/source
    /// ordering as fallback when CFG facts are absent. Exact path, error-exit,
    /// and interprocedural resource proof remains deferred.
    pub fn missing_cleanup(self, query: LifecycleQuery) -> Vec<PolicyViolation> {
        #[cfg(feature = "engine")]
        {
            crate::policy_queries::missing_cleanup(self.db, query)
        }
        #[cfg(not(feature = "engine"))]
        {
            self.db.query_missing_cleanup(query)
        }
    }
}

/// Preview data-flow policy view. Requesting this view maps to provider-backed `dataflow`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct DataFlow<'a> {
    db: &'a AnalysisDb,
}

impl<'a> DataFlow<'a> {
    /// Finds forbidden source-to-sink flows described by `query`.
    ///
    /// Answers bounded source-to-sink queries over private data-flow
    /// facts without exposing raw graph nodes, edges, or solver internals.
    pub fn forbidden(self, query: FlowQuery) -> Vec<PolicyViolation> {
        #[cfg(feature = "engine")]
        {
            crate::policy_queries::forbidden_flows(self.db, query)
        }
        #[cfg(not(feature = "engine"))]
        {
            self.db.query_forbidden_flows(query)
        }
    }

    /// Answers a data-flow question: every sink the tracked values reach, each
    /// with its path from a source, its precision, and what limited the
    /// analysis of the functions it passes.
    ///
    /// Go programs are answered from the typed frontend's SSA: summaries of
    /// each function per entering value, reused across its callers; access
    /// paths of two field steps (three with [`FlowSpec::deeper_paths`]);
    /// candidate callees from variable-type analysis, then the class
    /// hierarchy; models of library functions as data, the built-in ones and a
    /// repository's `[[go_flow_*]]` tables in `.polint/models/*.toml`. A
    /// library function without a model is assumed to pass its arguments to
    /// its result, and flows through such a step are
    /// [`FlowPrecision::Conservative`]. Memory is not flow-sensitive: a
    /// struct field or element that once held a tracked value keeps it. Each
    /// package has a step budget and each question a deadline; what they cut
    /// is in [`FlowAnswer::unknowns`] and on the flows they affect.
    ///
    /// TypeScript and JavaScript are answered by the same solver over their own
    /// flow program, which the first call lowers: callees from the refined call
    /// graph, and models in `[[ts_flow_*]]` tables. A value the program does
    /// not follow to its end, or a sink whose value it cannot trace back, is an
    /// unknown and makes [`FlowAnswer::is_complete`] false. A plain JavaScript
    /// handler is recognised by its parameters' names, so its flows are
    /// [`FlowPrecision::Heuristic`]. See `docs/facts/data-flow.md`.
    pub fn flows(self, spec: &FlowSpec) -> FlowAnswer {
        #[cfg(feature = "engine")]
        {
            crate::flow_queries::flows(self.db, spec)
        }
        #[cfg(not(feature = "engine"))]
        {
            self.db.query_data_flows(spec)
        }
    }
}

/// Reserved coverage fact view. Requesting this view currently maps to unsupported `coverage_facts`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct CoverageFacts<'a> {
    db: &'a AnalysisDb,
}

impl<'a> CoverageFacts<'a> {
    /// Returns all coverage facts currently stored in the database.
    pub fn all(self) -> &'a [CoverageFact] {
        self.db.coverage()
    }

    /// Iterates all coverage facts currently stored in the database.
    pub fn iter(self) -> std::slice::Iter<'a, CoverageFact> {
        self.db.coverage().iter()
    }
}

/// Reserved test-suite metric view. Requesting this view currently maps to unsupported `test_suite_metrics`.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct TestSuiteMetrics<'a> {
    _db: &'a AnalysisDb,
}

/// Diff-to-target-ref fact view for `polint review` rules.
///
/// Requesting this view maps to the `changeset` capability. The view is empty
/// under `polint check` (no diff is injected) and is populated only when
/// `polint review <ref>` runs, so a review rule can target changed paths and
/// changed line ranges as ordinary Rust code.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ChangedFiles<'a> {
    db: &'a AnalysisDb,
}

impl<'a> ChangedFiles<'a> {
    fn facts(self) -> Option<&'a ReviewChangeset> {
        self.db.changeset()
    }

    /// Iterates the changed files in stored order.
    ///
    /// `polint review` populates the changeset path-sorted (the git module sorts
    /// before injection), so iteration is deterministic in practice.
    pub fn iter(self) -> impl Iterator<Item = ChangedFileRef<'a>> {
        let db = self.db;
        self.facts()
            .map(|facts| facts.files.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(move |file| ChangedFileRef { file, db })
    }

    /// Returns true when no files changed (always true under `polint check`).
    pub fn is_empty(self) -> bool {
        self.facts().is_none_or(|facts| facts.files.is_empty())
    }

    /// Returns true when `path` (exact repo-relative, `/`-normalized) changed.
    pub fn contains_path(self, path: &str) -> bool {
        self.db.changed_file_by_path(path).is_some()
    }

    /// Returns true when any changed path matches the glob pattern.
    pub fn matches_glob(self, glob: &str) -> bool {
        self.iter().any(|file| file.matches_glob(glob))
    }

    /// Returns the new-side changed line ranges for `path`.
    ///
    /// Ranges are inclusive and 1-based. Returns `&[]` when the path did not
    /// change or was deleted (deleted files carry no new-side lines).
    pub fn lines_for(self, path: &str) -> &'a [(u32, u32)] {
        self.db
            .changed_file_by_path(path)
            .map(|file| file.new_line_ranges.as_slice())
            .unwrap_or(&[])
    }

    /// Borrows the eligible new-side worktree source text captured for the
    /// exact normalized repo-relative changed `path`.
    ///
    /// Equivalent to calling [`ChangedFileRef::source`] on the first matching
    /// entry (matching [`Self::lines_for`] when duplicate paths exist). Returns
    /// `None` when `path` is not in the changeset, was deleted, is absent from
    /// the worktree, is a symlink (including in-repo symlinks) or non-regular
    /// file, lies outside the run's discovery scope (the union of active rules'
    /// `files` scopes and CLI target paths), is excluded or gitignored, has an
    /// unsupported extension, was skipped by the file-size limit (with a
    /// `polint/capability` load diagnostic), or when source text was omitted on
    /// the wire (for example, an older engine). Unreadable or invalid-UTF-8
    /// eligible files fail the run with a read error rather than returning
    /// `None`. An existing eligible empty file returns `Some("")`. Performs no
    /// filesystem I/O.
    pub fn source(&self, path: &str) -> Option<&'a str> {
        let file = self.db.changed_file_by_path(path)?;
        ChangedFileRef { file, db: self.db }.source()
    }
}

/// A single changed file in a `polint review` diff.
///
/// Yielded by [`ChangedFiles::iter`]; a thin borrow over one changed entry.
#[derive(Clone, Copy)]
pub struct ChangedFileRef<'a> {
    file: &'a ChangedFile,
    db: &'a AnalysisDb,
}

impl<'a> ChangedFileRef<'a> {
    /// The repo-relative, `/`-normalized path, matching `Diagnostic.file`.
    pub fn path(self) -> &'a str {
        &self.file.path
    }

    /// How this file changed relative to the target ref.
    pub fn status(self) -> ChangeStatus {
        self.file.status
    }

    /// The new-side changed line ranges (inclusive, 1-based); empty if deleted.
    pub fn lines(self) -> &'a [(u32, u32)] {
        &self.file.new_line_ranges
    }

    /// Borrows the eligible new-side worktree source text captured for this
    /// changed file in the current run.
    ///
    /// Returns `None` for deleted files, paths absent from the worktree,
    /// symlinks (including in-repo symlinks) or non-regular files, paths
    /// outside the run's discovery scope (the union of active rules' `files`
    /// scopes and CLI target paths), excluded or gitignored paths, unsupported
    /// extensions, oversized files skipped with a `polint/capability` load
    /// diagnostic, or runs where source text was omitted on the wire (such as
    /// an older engine). Unreadable or invalid-UTF-8 eligible files fail the
    /// run with a read error rather than returning `None`. Returns `Some("")`
    /// for an existing eligible empty file. For renamed files this borrows the
    /// new-side path's text. Performs no filesystem I/O.
    pub fn source(&self) -> Option<&'a str> {
        if self.is_deleted() {
            return None;
        }
        self.db.source_text_by_path(&self.file.path)
    }

    /// Returns true when this file's path matches the glob pattern.
    pub fn matches_glob(self, glob: &str) -> bool {
        crate::sdk::scope::glob_matches(glob, &self.file.path)
    }

    /// Returns true when this file was added.
    pub fn is_added(self) -> bool {
        matches!(self.file.status, ChangeStatus::Added)
    }

    /// Returns true when this file was modified.
    pub fn is_modified(self) -> bool {
        matches!(self.file.status, ChangeStatus::Modified)
    }

    /// Returns true when this file was deleted.
    pub fn is_deleted(self) -> bool {
        matches!(self.file.status, ChangeStatus::Deleted)
    }

    /// Returns true when this file was renamed.
    pub fn is_renamed(self) -> bool {
        matches!(self.file.status, ChangeStatus::Renamed)
    }
}

/// Hidden trait used by the `#[polint::rule]` macro to construct fact views.
#[doc(hidden)]
pub trait FactView<'a>: Sized {
    /// Builds a view for the current analysis database.
    fn build(db: &'a AnalysisDb) -> Self;

    /// Builds the view a rule requested optionally: `None` when the run could
    /// not provide its capability.
    fn build_optional(db: &'a AnalysisDb) -> Option<Self> {
        Some(Self::build(db))
    }
}

macro_rules! impl_fact_view {
    ($ty:ident) => {
        impl<'a> FactView<'a> for $ty<'a> {
            fn build(db: &'a AnalysisDb) -> Self {
                Self { db }
            }
        }
    };
    ($ty:ident, $field:ident) => {
        impl<'a> FactView<'a> for $ty<'a> {
            fn build(db: &'a AnalysisDb) -> Self {
                Self { $field: db }
            }
        }
    };
}

impl_fact_view!(SourceFiles);
impl_fact_view!(Packages);
impl_fact_view!(Functions);
impl_fact_view!(FileMetrics);
impl_fact_view!(FunctionMetrics);
impl_fact_view!(ComplexityMetrics);
impl_fact_view!(Imports);
impl_fact_view!(ResolvedImports);
impl_fact_view!(ModuleGraphFacts);
impl_fact_view!(Symbols);
impl_fact_view!(References);
impl_fact_view!(BranchObligations);
impl_fact_view!(GoTests);
impl_fact_view!(GoTypeDecls);
impl_fact_view!(TsComponents);
impl_fact_view!(TsClasses);
impl_fact_view!(StringLiterals);
impl_fact_view!(JsxAttributes);
impl_fact_view!(CoverageFacts);
impl_fact_view!(ChangedFiles);
impl_fact_view!(Cfg, _db);
impl<'a> FactView<'a> for CallGraph<'a> {
    fn build(db: &'a AnalysisDb) -> Self {
        Self { db }
    }

    fn build_optional(db: &'a AnalysisDb) -> Option<Self> {
        db.capability_available("call_graph")
            .then(|| Self::build(db))
    }
}

impl<'a> FactView<'a> for GoTypes<'a> {
    fn build(db: &'a AnalysisDb) -> Self {
        Self { db }
    }

    fn build_optional(db: &'a AnalysisDb) -> Option<Self> {
        db.capability_available("go_types").then(|| Self::build(db))
    }
}

impl<'a> FactView<'a> for Routes<'a> {
    fn build(db: &'a AnalysisDb) -> Self {
        Self { db }
    }

    fn build_optional(db: &'a AnalysisDb) -> Option<Self> {
        db.capability_available("routes").then(|| Self::build(db))
    }
}
impl_fact_view!(Events);
impl_fact_view!(Calls);
impl_fact_view!(ControlFlow);
impl_fact_view!(DataFlow);
impl_fact_view!(TestSuiteMetrics, _db);

/// Exact repo-relative path index over [`SourceFile`] rows shared by full and
/// thin databases.
///
/// When `files` is already in non-decreasing `relative_path` order, lookups use
/// a lower-bound binary search directly with zero heap allocation. Otherwise
/// stores sorted row indices preserving exact first-match semantics without
/// reordering `files`.
#[derive(Debug, Clone)]
pub(crate) enum SourceFilePathIndex {
    Sorted,
    Order(Box<[usize]>),
}

impl SourceFilePathIndex {
    pub(crate) fn build(files: &[SourceFile]) -> Self {
        if files
            .windows(2)
            .all(|pair| pair[0].relative_path <= pair[1].relative_path)
        {
            return Self::Sorted;
        }
        let mut indices: Vec<usize> = (0..files.len()).collect();
        #[cfg(feature = "engine")]
        indices.sort_by(|&left, &right| {
            files[left]
                .relative_path
                .cmp(&files[right].relative_path)
                .then_with(|| left.cmp(&right))
        });
        #[cfg(not(feature = "engine"))]
        crate::internal_core::sort_by_dyn(&mut indices, |&left, &right| {
            files[left]
                .relative_path
                .cmp(&files[right].relative_path)
                .then_with(|| left.cmp(&right))
        });
        Self::Order(indices.into_boxed_slice())
    }

    pub(crate) fn find<'a>(&self, files: &'a [SourceFile], path: &str) -> Option<&'a SourceFile> {
        if files.is_empty() {
            return None;
        }
        match self {
            Self::Sorted => {
                let pos = files.partition_point(|file| file.relative_path.as_str() < path);
                files.get(pos).filter(|file| file.relative_path == path)
            }
            Self::Order(order) => {
                let pos =
                    order.partition_point(|&index| files[index].relative_path.as_str() < path);
                order
                    .get(pos)
                    .and_then(|&index| files.get(index))
                    .filter(|file| file.relative_path == path)
            }
        }
    }
}

/// Minimum dense-table capacity used by bounded dense ID and adjacency indexes
/// so small sparse IDs stay in a compact flat table while extreme outliers route
/// to the overflow map.
const MIN_SPARSE_DENSE_CAP: usize = 64;

/// Checked ID-to-row index shared by full and thin databases.
///
/// When every row `i` in `0..facts.len()` carries ID `i`, stores [`Self::Identity`]
/// with zero heap allocation and resolves lookups with a single bounds check.
/// Otherwise builds a bounded dense table plus an overflow map preserving exact
/// first-match semantics for sparse, out-of-order, or duplicate IDs.
#[derive(Debug, Clone, Default)]
pub(crate) enum CheckedDenseIdIndex {
    #[default]
    Identity,
    Table {
        by_id: Box<[usize]>,
        overflow: foldhash::HashMap<u64, usize>,
    },
}

impl CheckedDenseIdIndex {
    pub(crate) fn build<T>(
        base_id_count: usize,
        facts: &[T],
        raw_id_for: impl Fn(&T) -> u64,
    ) -> Self {
        if facts.is_empty()
            || facts
                .iter()
                .enumerate()
                .all(|(index, fact)| raw_id_for(fact) == index as u64)
        {
            return Self::Identity;
        }

        let dense_cap = base_id_count
            .max(facts.len().saturating_mul(2))
            .max(MIN_SPARSE_DENSE_CAP);
        let mut dense_len = 0usize;
        for fact in facts {
            if let Ok(index) = usize::try_from(raw_id_for(fact))
                && let Some(needed) = index.checked_add(1)
                && needed <= dense_cap
            {
                dense_len = dense_len.max(needed);
            }
        }

        let mut by_id = if dense_len == 0 {
            Box::default()
        } else {
            vec![usize::MAX; dense_len].into_boxed_slice()
        };
        let mut overflow: foldhash::HashMap<u64, usize> = Default::default();
        for (fact_index, fact) in facts.iter().enumerate() {
            let raw_id = raw_id_for(fact);
            if let Ok(index) = usize::try_from(raw_id)
                && let Some(slot) = by_id.get_mut(index)
            {
                if *slot == usize::MAX {
                    *slot = fact_index;
                }
            } else {
                overflow.entry(raw_id).or_insert(fact_index);
            }
        }
        Self::Table { by_id, overflow }
    }

    pub(crate) fn get<'a, T>(&self, raw_id: u64, facts: &'a [T]) -> Option<&'a T> {
        match self {
            Self::Identity => usize::try_from(raw_id).ok().and_then(|i| facts.get(i)),
            Self::Table { by_id, overflow } => {
                if let Ok(index) = usize::try_from(raw_id)
                    && let Some(&fact_index) = by_id.get(index)
                {
                    return (fact_index != usize::MAX)
                        .then(|| facts.get(fact_index))
                        .flatten();
                }
                if overflow.is_empty() {
                    return None;
                }
                overflow
                    .get(&raw_id)
                    .and_then(|&fact_index| facts.get(fact_index))
            }
        }
    }
}

/// Iterator over borrowed fact rows selected by a lazy SDK index in exact
/// database storage order.
pub(crate) enum IndexedFactIter<'a, T> {
    Empty,
    One(Option<&'a T>),
    Many {
        facts: &'a [T],
        indices: std::slice::Iter<'a, usize>,
    },
}

impl<'a, T> Iterator for IndexedFactIter<'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(item) => item.take(),
            Self::Many { facts, indices } => indices.by_ref().find_map(|&index| facts.get(index)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Empty => (0, Some(0)),
            Self::One(Some(_)) => (1, Some(1)),
            Self::One(None) => (0, Some(0)),
            Self::Many { indices, .. } => (0, indices.size_hint().1),
        }
    }
}

#[derive(Debug, Clone)]
enum IndexedRows {
    One(usize),
    Many(Box<[usize]>),
}

enum BuilderRows {
    One(usize),
    Many(Vec<usize>),
}

impl BuilderRows {
    fn push(&mut self, index: usize) {
        match self {
            Self::One(first) => {
                let first = *first;
                *self = Self::Many(vec![first, index]);
            }
            Self::Many(indices) => indices.push(index),
        }
    }

    fn freeze(self) -> IndexedRows {
        match self {
            Self::One(index) => IndexedRows::One(index),
            Self::Many(indices) => IndexedRows::Many(indices.into_boxed_slice()),
        }
    }
}

/// Reusable string-keyed index mapping exact keys to database row positions in
/// exact ascending storage order.
#[derive(Debug, Clone, Default)]
pub(crate) struct StringRowIndex {
    by_key: foldhash::HashMap<Box<str>, IndexedRows>,
}

impl StringRowIndex {
    pub(crate) fn build_resolved_imports_by_specifier(db: &AnalysisDb) -> Self {
        let resolved_imports = db.resolved_imports();
        if resolved_imports.is_empty() || db.imports().is_empty() {
            return Self::default();
        }
        let mut map: foldhash::HashMap<&str, BuilderRows> =
            foldhash::HashMap::with_capacity_and_hasher(
                resolved_imports.len().min(64),
                Default::default(),
            );
        for (index, resolved) in resolved_imports.iter().enumerate() {
            let Some(import) = db.import_by_id(resolved.import) else {
                continue;
            };
            match map.get_mut(import.path.as_str()) {
                Some(rows) => rows.push(index),
                None => {
                    map.insert(import.path.as_str(), BuilderRows::One(index));
                }
            }
        }
        Self::from_builder_map(map)
    }

    pub(crate) fn build_module_nodes_by_package(db: &AnalysisDb) -> Self {
        let nodes = db.module_nodes();
        if nodes.is_empty() {
            return Self::default();
        }
        let mut map: foldhash::HashMap<&str, BuilderRows> =
            foldhash::HashMap::with_capacity_and_hasher(nodes.len(), Default::default());
        for (index, node) in nodes.iter().enumerate() {
            let label = node.label.as_str();
            match map.get_mut(label) {
                Some(rows) => rows.push(index),
                None => {
                    map.insert(label, BuilderRows::One(index));
                }
            }
            if let Some(package_id) = node.package
                && let Some(package) = db.package_by_id(package_id)
                && package.name.as_str() != label
            {
                let package_name = package.name.as_str();
                match map.get_mut(package_name) {
                    Some(rows) => rows.push(index),
                    None => {
                        map.insert(package_name, BuilderRows::One(index));
                    }
                }
            }
        }
        Self::from_builder_map(map)
    }

    fn from_builder_map(map: foldhash::HashMap<&str, BuilderRows>) -> Self {
        let mut by_key = foldhash::HashMap::with_capacity_and_hasher(map.len(), Default::default());
        for (key, rows) in map {
            by_key.insert(Box::<str>::from(key), rows.freeze());
        }
        Self { by_key }
    }

    pub(crate) fn rows<'a, T>(&'a self, key: &str, facts: &'a [T]) -> IndexedFactIter<'a, T> {
        match self.by_key.get(key) {
            None => IndexedFactIter::Empty,
            Some(IndexedRows::One(index)) => IndexedFactIter::One(facts.get(*index)),
            Some(IndexedRows::Many(indices)) => IndexedFactIter::Many {
                facts,
                indices: indices.iter(),
            },
        }
    }
}

/// Ordered CSR adjacency index over [`ModuleEdge`] rows, with bounded dense
/// storage plus an overflow map for sparse or out-of-range [`ModuleNodeId`]s.
///
/// Retains exact database edge order per node and records whether every edge
/// endpoint lies inside a bounded dense domain so BFS reachability can safely
/// use a visited bitmap when dense and fall back to a hash set otherwise.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModuleEdgeAdjacencyIndex {
    offsets: Box<[usize]>,
    edge_indices: Box<[usize]>,
    overflow: foldhash::HashMap<ModuleNodeId, Box<[usize]>>,
    dense_endpoint_len: Option<usize>,
}

impl ModuleEdgeAdjacencyIndex {
    pub(crate) fn build(
        node_count: usize,
        edges: &[ModuleEdge],
        key_for: impl Fn(&ModuleEdge) -> ModuleNodeId,
    ) -> Self {
        if edges.is_empty() {
            return Self {
                offsets: Box::default(),
                edge_indices: Box::default(),
                overflow: Default::default(),
                dense_endpoint_len: Some(0),
            };
        }

        let dense_cap = node_count
            .max(edges.len().saturating_mul(2))
            .max(MIN_SPARSE_DENSE_CAP);
        let mut dense_key_len = 0usize;
        let mut all_endpoints_dense = true;
        let mut dense_endpoint_len = 0usize;
        for edge in edges {
            if let Ok(key_idx) = usize::try_from(key_for(edge).raw())
                && let Some(needed) = key_idx.checked_add(1)
                && needed <= dense_cap
            {
                dense_key_len = dense_key_len.max(needed);
            }
            if all_endpoints_dense {
                let max_ep = edge.from.raw().max(edge.to.raw());
                if let Ok(ep_idx) = usize::try_from(max_ep)
                    && let Some(needed) = ep_idx.checked_add(1)
                    && needed <= dense_cap
                {
                    dense_endpoint_len = dense_endpoint_len.max(needed);
                } else {
                    all_endpoints_dense = false;
                }
            }
        }

        let mut offsets = if dense_key_len > 0 {
            vec![0usize; dense_key_len + 1]
        } else {
            Vec::new()
        };
        let mut overflow_vecs: foldhash::HashMap<ModuleNodeId, Vec<usize>> = Default::default();
        for (edge_idx, edge) in edges.iter().enumerate() {
            let key_id = key_for(edge);
            if let Ok(key_idx) = usize::try_from(key_id.raw())
                && key_idx < dense_key_len
            {
                offsets[key_idx + 1] += 1;
            } else {
                overflow_vecs.entry(key_id).or_default().push(edge_idx);
            }
        }

        let edge_indices = if dense_key_len > 0 {
            for i in 0..dense_key_len {
                offsets[i + 1] += offsets[i];
            }
            let total_dense = offsets[dense_key_len];
            let mut edge_indices = vec![0usize; total_dense];
            let mut cursor = offsets[..dense_key_len].to_vec();
            for (edge_idx, edge) in edges.iter().enumerate() {
                if let Ok(key_idx) = usize::try_from(key_for(edge).raw())
                    && key_idx < dense_key_len
                {
                    let slot = cursor[key_idx];
                    edge_indices[slot] = edge_idx;
                    cursor[key_idx] = slot + 1;
                }
            }
            edge_indices.into_boxed_slice()
        } else {
            Box::default()
        };

        let overflow = overflow_vecs
            .into_iter()
            .map(|(node, indices)| (node, indices.into_boxed_slice()))
            .collect();

        Self {
            offsets: offsets.into_boxed_slice(),
            edge_indices,
            overflow,
            dense_endpoint_len: all_endpoints_dense.then_some(dense_endpoint_len),
        }
    }

    pub(crate) fn dense_endpoint_len(&self) -> Option<usize> {
        self.dense_endpoint_len
    }

    pub(crate) fn edge_indices_for(&self, node: ModuleNodeId) -> &[usize] {
        let dense_key_len = self.offsets.len().saturating_sub(1);
        if let Ok(index) = usize::try_from(node.raw())
            && index < dense_key_len
        {
            let start = self.offsets[index];
            let end = self.offsets[index + 1];
            return &self.edge_indices[start..end];
        }
        if self.overflow.is_empty() {
            return &[];
        }
        self.overflow.get(&node).map(Box::as_ref).unwrap_or(&[])
    }

    pub(crate) fn edges<'a>(
        &'a self,
        node: ModuleNodeId,
        edges: &'a [ModuleEdge],
    ) -> IndexedFactIter<'a, ModuleEdge> {
        let indices = self.edge_indices_for(node);
        if indices.is_empty() {
            IndexedFactIter::Empty
        } else {
            IndexedFactIter::Many {
                facts: edges,
                indices: indices.iter(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        AnalysisDb, ComplexityMetricFact, DefinitionFact, DefinitionId, DefinitionKind,
        FileMetricFact, FunctionFact, FunctionId, FunctionMetricFact, ImportFact, ModuleEdge,
        ModuleEdgeId, ModuleEdgeKind, ModuleNode, ModuleNodeId, ModuleNodeKind, ReferenceFact,
        ReferenceId, ReferenceKind, ResolutionPrecision, ResolutionStatus, ResolvedImportFact,
        ResolvedImportId, Span, SymbolFact, SymbolId, SymbolKind, SymbolNamespace, SymbolPrecision,
        SymbolResolutionStatus, UnresolvedReason,
    };
    use std::path::PathBuf;

    #[test]
    fn metric_views_query_by_file_function_language_and_threshold() {
        let mut db = AnalysisDb::new();
        let go_file = db.add_file(
            PathBuf::from("src/router.go"),
            "src/router.go".to_string(),
            "package app\nfunc route() {}\n".to_string(),
        );
        let ts_file = db.add_file(
            PathBuf::from("src/panel.ts"),
            "src/panel.ts".to_string(),
            "export function Panel() {}\n".to_string(),
        );
        let route_function = FunctionId::from_raw(0);
        let panel_function = FunctionId::from_raw(1);
        let route_span = Span::new(go_file, 12, 27, 2, 1, 2, 16);
        let panel_span = Span::new(ts_file, 0, 26, 1, 1, 1, 27);

        db.replace_metric_facts(
            vec![
                FileMetricFact::new(go_file, Language::Go, 2, 2, 28, 1),
                FileMetricFact::new(ts_file, Language::TypeScript, 1, 1, 27, 1),
            ],
            vec![
                FunctionMetricFact::new(
                    route_function,
                    go_file,
                    "route".to_string(),
                    route_span.clone(),
                    Language::Go,
                    1,
                    15,
                ),
                FunctionMetricFact::new(
                    panel_function,
                    ts_file,
                    "Panel".to_string(),
                    panel_span.clone(),
                    Language::TypeScript,
                    1,
                    26,
                ),
            ],
            vec![
                ComplexityMetricFact::new(
                    route_function,
                    go_file,
                    "route".to_string(),
                    route_span,
                    Language::Go,
                    1,
                ),
                ComplexityMetricFact::new(
                    panel_function,
                    ts_file,
                    "Panel".to_string(),
                    panel_span,
                    Language::TypeScript,
                    3,
                ),
            ],
        );

        let files = FileMetrics::build(&db);
        let functions = FunctionMetrics::build(&db);
        let complexity = ComplexityMetrics::build(&db);

        assert_eq!(
            files.get(go_file).map(|metric| metric.function_count),
            Some(1)
        );
        assert_eq!(
            files
                .for_language(Language::TypeScript)
                .map(|metric| metric.file)
                .collect::<Vec<_>>(),
            vec![ts_file]
        );
        assert_eq!(
            files
                .over_line_count(1)
                .map(|metric| metric.file)
                .collect::<Vec<_>>(),
            vec![go_file]
        );
        assert_eq!(
            files
                .over_byte_count(27)
                .map(|metric| metric.file)
                .collect::<Vec<_>>(),
            vec![go_file]
        );
        assert!(files.over_function_count(1).next().is_none());
        assert_eq!(
            functions
                .for_file(go_file)
                .map(|metric| metric.name.as_str())
                .collect::<Vec<_>>(),
            vec!["route"]
        );
        assert_eq!(
            functions
                .get(panel_function)
                .map(|metric| metric.name.as_str()),
            Some("Panel")
        );
        assert_eq!(
            functions
                .over_line_count(0)
                .map(|metric| metric.function)
                .collect::<Vec<_>>(),
            vec![route_function, panel_function]
        );
        assert_eq!(
            functions
                .over_byte_count(20)
                .map(|metric| metric.function)
                .collect::<Vec<_>>(),
            vec![panel_function]
        );
        assert_eq!(
            complexity
                .for_file(ts_file)
                .map(|metric| metric.cyclomatic_complexity)
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(
            complexity
                .over(1)
                .map(|metric| metric.function)
                .collect::<Vec<_>>(),
            vec![panel_function]
        );
        assert_eq!(
            complexity
                .over_complexity(1)
                .map(|metric| metric.function)
                .collect::<Vec<_>>(),
            vec![panel_function]
        );
    }

    #[test]
    fn function_file_index_preserves_sparse_order_and_refreshes_after_mutation() {
        let mut db = AnalysisDb::new();
        let first_file = db.add_file(
            PathBuf::from("src/first.go"),
            "src/first.go".to_string(),
            "package first\n".to_string(),
        );
        let second_file = db.add_file(
            PathBuf::from("src/second.go"),
            "src/second.go".to_string(),
            "package second\n".to_string(),
        );
        let first_span = Span::point(first_file, 1, 1);
        let second_span = Span::point(second_file, 1, 1);

        db.push_function(FunctionFact::new(
            FunctionId::from_raw(99),
            first_file,
            "first".to_string(),
            first_span.clone(),
            Language::Go,
            false,
            true,
            1,
            Vec::new(),
        ));
        db.push_function(FunctionFact::new(
            FunctionId::from_raw(99),
            second_file,
            "second".to_string(),
            second_span,
            Language::Go,
            false,
            true,
            1,
            Vec::new(),
        ));
        db.push_function(FunctionFact::new(
            FunctionId::from_raw(99),
            first_file,
            "third".to_string(),
            first_span.clone(),
            Language::Go,
            false,
            true,
            1,
            Vec::new(),
        ));

        let first_query = Functions::build(&db)
            .for_file(first_file)
            .map(|function| function.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(first_query, ["first", "third"]);

        db.push_function(FunctionFact::new(
            FunctionId::from_raw(99),
            first_file,
            "fourth".to_string(),
            first_span,
            Language::Go,
            false,
            true,
            1,
            Vec::new(),
        ));

        let functions = Functions::build(&db);
        let refreshed = functions.for_file(first_file).collect::<Vec<_>>();
        assert_eq!(
            refreshed
                .iter()
                .map(|function| function.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "third", "fourth"]
        );
        assert!(std::ptr::eq(refreshed[1], &functions.all()[2]));
    }

    #[test]
    fn go_syntax_file_indexes_preserve_sparse_storage_order_after_finalization() {
        let mut db = AnalysisDb::new();
        let first_file = db.add_file(
            PathBuf::from("src/first.go"),
            "src/first.go".to_string(),
            "package first\n".to_string(),
        );
        let second_file = db.add_file(
            PathBuf::from("src/second.go"),
            "src/second.go".to_string(),
            "package second\n".to_string(),
        );
        let first_span = Span::point(first_file, 1, 1);
        let second_span = Span::point(second_file, 1, 1);

        for (file, path, span) in [
            (first_file, "first-a", first_span.clone()),
            (second_file, "second", second_span.clone()),
            (first_file, "first-b", first_span.clone()),
        ] {
            db.push_import(ImportFact::new(
                ImportId::from_raw(99),
                file,
                None,
                path.to_string(),
                span,
                Language::Go,
            ));
        }
        for (file, condition, span) in [
            (first_file, "first-a", first_span.clone()),
            (second_file, "second", second_span.clone()),
            (first_file, "first-b", first_span.clone()),
        ] {
            db.push_branch(BranchObligation::new(
                crate::core::BranchId::from_raw(99),
                None,
                file,
                span,
                condition.to_string(),
                "true".to_string(),
                false,
                condition.to_string(),
            ));
        }
        for (file, name, span) in [
            (first_file, "first-a", first_span.clone()),
            (second_file, "second", second_span),
            (first_file, "first-b", first_span),
        ] {
            db.push_test(TestFact::new(
                file,
                None,
                name.to_string(),
                span,
                Vec::new(),
                0,
                0,
                Vec::new(),
                0,
            ));
        }
        db.finish_all_fact_meta_insertions();

        assert_eq!(
            (
                Imports::build(&db)
                    .for_file(first_file)
                    .map(|fact| fact.path.as_str())
                    .collect::<Vec<_>>(),
                BranchObligations::build(&db)
                    .for_file(first_file)
                    .map(|fact| fact.condition_text.as_str())
                    .collect::<Vec<_>>(),
                GoTests::build(&db)
                    .for_file(first_file)
                    .map(|fact| fact.name.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                vec!["first-a", "first-b"],
                vec!["first-a", "first-b"],
                vec!["first-a", "first-b"],
            )
        );
    }

    #[test]
    fn ts_syntax_file_indexes_preserve_sparse_storage_order_after_finalization() {
        let mut db = AnalysisDb::new();
        let first_file = db.add_file(
            PathBuf::from("src/first.tsx"),
            "src/first.tsx".to_string(),
            "export const First = () => null;\n".to_string(),
        );
        let second_file = db.add_file(
            PathBuf::from("src/second.tsx"),
            "src/second.tsx".to_string(),
            "export const Second = () => null;\n".to_string(),
        );
        let first_span = Span::point(first_file, 1, 1);
        let second_span = Span::point(second_file, 1, 1);

        for (file, name, span) in [
            (first_file, "first-a", first_span.clone()),
            (second_file, "second", second_span.clone()),
            (first_file, "first-b", first_span.clone()),
        ] {
            db.push_ts_component(TsComponentFact::new(file, None, name.to_string(), span));
        }
        for (file, name, span) in [
            (first_file, "first-a", first_span.clone()),
            (second_file, "second", second_span.clone()),
            (first_file, "first-b", first_span.clone()),
        ] {
            db.push_ts_class(TsClassFact::new(file, name.to_string(), span, true, true));
        }
        for (file, value, span) in [
            (first_file, "first-a", first_span.clone()),
            (second_file, "second", second_span.clone()),
            (first_file, "first-b", first_span.clone()),
        ] {
            db.push_string_literal(StringLiteralFact::new(
                file,
                value.to_string(),
                span,
                Language::Tsx,
            ));
        }
        for (file, name, span) in [
            (first_file, "first-a", first_span.clone()),
            (second_file, "second", second_span),
            (first_file, "first-b", first_span),
        ] {
            db.push_jsx_attribute(JsxAttributeFact::new(file, name.to_string(), None, span));
        }
        db.finish_all_fact_meta_insertions();

        assert_eq!(
            (
                TsComponents::build(&db)
                    .for_file(first_file)
                    .map(|fact| fact.name.as_str())
                    .collect::<Vec<_>>(),
                TsClasses::build(&db)
                    .for_file(first_file)
                    .map(|fact| fact.name.as_str())
                    .collect::<Vec<_>>(),
                StringLiterals::build(&db)
                    .for_file(first_file)
                    .map(|fact| fact.value.as_str())
                    .collect::<Vec<_>>(),
                JsxAttributes::build(&db)
                    .for_file(first_file)
                    .map(|fact| fact.name.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                vec!["first-a", "first-b"],
                vec!["first-a", "first-b"],
                vec!["first-a", "first-b"],
                vec!["first-a", "first-b"],
            )
        );
    }

    #[test]
    fn metric_id_indexes_follow_ids_instead_of_fact_positions() {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/app.ts"),
            "src/app.ts".to_string(),
            "function first() {}\nfunction second() {}\n".to_string(),
        );
        let first_span = Span::new(file, 0, 19, 1, 1, 1, 20);
        let second_span = Span::new(file, 20, 40, 2, 1, 2, 21);
        let first = db.push_function(FunctionFact::new(
            FunctionId::from_raw(99),
            file,
            "first".to_string(),
            first_span.clone(),
            Language::TypeScript,
            false,
            true,
            1,
            Vec::new(),
        ));
        let second = db.push_function(FunctionFact::new(
            FunctionId::from_raw(99),
            file,
            "second".to_string(),
            second_span.clone(),
            Language::TypeScript,
            false,
            true,
            4,
            Vec::new(),
        ));

        db.replace_metric_facts(
            Vec::new(),
            vec![
                FunctionMetricFact::new(
                    second,
                    file,
                    "second".to_string(),
                    second_span.clone(),
                    Language::TypeScript,
                    1,
                    20,
                ),
                FunctionMetricFact::new(
                    first,
                    file,
                    "first".to_string(),
                    first_span.clone(),
                    Language::TypeScript,
                    1,
                    19,
                ),
            ],
            vec![
                ComplexityMetricFact::new(
                    second,
                    file,
                    "second".to_string(),
                    second_span,
                    Language::TypeScript,
                    4,
                ),
                ComplexityMetricFact::new(
                    first,
                    file,
                    "first".to_string(),
                    first_span,
                    Language::TypeScript,
                    1,
                ),
            ],
        );
        db.finish_all_fact_meta_insertions();

        let function_metrics = FunctionMetrics::build(&db);
        let complexity_metrics = ComplexityMetrics::build(&db);
        assert_eq!(
            function_metrics
                .get(first)
                .map(|metric| metric.name.as_str()),
            Some("first")
        );
        assert_eq!(
            complexity_metrics
                .get(second)
                .map(|metric| metric.cyclomatic_complexity),
            Some(4)
        );
        assert!(std::ptr::eq(
            function_metrics.get(first).unwrap(),
            &function_metrics.all()[1]
        ));
    }

    #[test]
    fn module_graph_sdk_views_resolved_imports_queries() {
        let mut db = AnalysisDb::new();
        let source_file = db.add_file(
            PathBuf::from("src/app.ts"),
            "src/app.ts".to_string(),
            "import { Button } from './button';\nimport missing from './missing';\n".to_string(),
        );
        let target_file = db.add_file(
            PathBuf::from("src/button.ts"),
            "src/button.ts".to_string(),
            "export function Button() {}\n".to_string(),
        );
        let span = Span::point(source_file, 1, 1);
        let local_import = db.push_import(ImportFact::new(
            crate::core::ImportId::from_raw(99),
            source_file,
            None,
            "./button".to_string(),
            span.clone(),
            crate::core::Language::TypeScript,
        ));
        let missing_import = db.push_import(ImportFact::new(
            crate::core::ImportId::from_raw(99),
            source_file,
            None,
            "./missing".to_string(),
            span,
            crate::core::Language::TypeScript,
        ));

        db.replace_module_graph_facts(
            vec![
                ResolvedImportFact::new(
                    ResolvedImportId::from_raw(99),
                    local_import,
                    source_file,
                    Some(ModuleNodeId::from_raw(1)),
                    ResolutionStatus::Resolved,
                    ResolutionPrecision::ExactFile,
                    None,
                ),
                ResolvedImportFact::new(
                    ResolvedImportId::from_raw(99),
                    missing_import,
                    source_file,
                    None,
                    ResolutionStatus::Unresolved,
                    ResolutionPrecision::None,
                    Some(UnresolvedReason::NotFound),
                ),
            ],
            vec![
                ModuleNode::new(
                    ModuleNodeId::from_raw(99),
                    ModuleNodeKind::File,
                    "src/app.ts".to_string(),
                    Some(source_file),
                    None,
                    Some(crate::core::Language::TypeScript),
                ),
                ModuleNode::new(
                    ModuleNodeId::from_raw(99),
                    ModuleNodeKind::File,
                    "src/button.ts".to_string(),
                    Some(target_file),
                    None,
                    Some(crate::core::Language::TypeScript),
                ),
            ],
            Vec::new(),
        );

        let resolved = ResolvedImports::build(&db);
        assert_eq!(resolved.all().len(), 2);
        assert_eq!(
            resolved.iter().map(|fact| fact.id).collect::<Vec<_>>(),
            vec![ResolvedImportId::from_raw(0), ResolvedImportId::from_raw(1)]
        );
        assert_eq!(
            resolved
                .for_file(source_file)
                .map(|fact| fact.import)
                .collect::<Vec<_>>(),
            vec![local_import, missing_import]
        );
        assert_eq!(
            resolved
                .resolved_for_file(source_file)
                .map(|fact| fact.import)
                .collect::<Vec<_>>(),
            vec![local_import]
        );
        assert_eq!(
            resolved
                .by_specifier("./missing")
                .map(|fact| fact.import)
                .collect::<Vec<_>>(),
            vec![missing_import]
        );
        assert_eq!(
            resolved
                .unresolved()
                .map(|fact| fact.import)
                .collect::<Vec<_>>(),
            vec![missing_import]
        );
        assert!(resolved.dynamic().next().is_none());
        assert!(resolved.unsupported().next().is_none());
        assert_eq!(
            resolved
                .unresolved_for_file(source_file)
                .map(|fact| fact.import)
                .collect::<Vec<_>>(),
            vec![missing_import]
        );
        assert_eq!(
            resolved
                .for_import(local_import)
                .map(|fact| fact.target_node),
            Some(Some(ModuleNodeId::from_raw(1)))
        );
    }

    #[test]
    fn module_graph_sdk_views_graph_queries_are_deterministic() {
        let mut db = AnalysisDb::new();
        let app_file = db.add_file(
            PathBuf::from("src/app.ts"),
            "src/app.ts".to_string(),
            "import { Button } from './button';\nimport React from 'react';\n".to_string(),
        );
        let button_file = db.add_file(
            PathBuf::from("src/button.ts"),
            "src/button.ts".to_string(),
            "import { token } from './tokens';\nexport function Button() {}\n".to_string(),
        );
        let token_file = db.add_file(
            PathBuf::from("src/tokens.ts"),
            "src/tokens.ts".to_string(),
            "export const token = 'primary';\n".to_string(),
        );
        let app_import = db.push_import(ImportFact::new(
            crate::core::ImportId::from_raw(99),
            app_file,
            None,
            "./button".to_string(),
            Span::point(app_file, 1, 1),
            crate::core::Language::TypeScript,
        ));
        let react_import = db.push_import(ImportFact::new(
            crate::core::ImportId::from_raw(99),
            app_file,
            None,
            "react".to_string(),
            Span::point(app_file, 2, 1),
            crate::core::Language::TypeScript,
        ));
        let token_import = db.push_import(ImportFact::new(
            crate::core::ImportId::from_raw(99),
            button_file,
            None,
            "./tokens".to_string(),
            Span::point(button_file, 1, 1),
            crate::core::Language::TypeScript,
        ));

        db.replace_module_graph_facts(
            vec![
                ResolvedImportFact::new(
                    ResolvedImportId::from_raw(99),
                    app_import,
                    app_file,
                    Some(ModuleNodeId::from_raw(1)),
                    ResolutionStatus::Resolved,
                    ResolutionPrecision::ExactFile,
                    None,
                ),
                ResolvedImportFact::new(
                    ResolvedImportId::from_raw(99),
                    react_import,
                    app_file,
                    Some(ModuleNodeId::from_raw(3)),
                    ResolutionStatus::External,
                    ResolutionPrecision::ExternalPackage,
                    None,
                ),
                ResolvedImportFact::new(
                    ResolvedImportId::from_raw(99),
                    token_import,
                    button_file,
                    Some(ModuleNodeId::from_raw(2)),
                    ResolutionStatus::Resolved,
                    ResolutionPrecision::ExactFile,
                    None,
                ),
            ],
            vec![
                ModuleNode::new(
                    ModuleNodeId::from_raw(99),
                    ModuleNodeKind::File,
                    "src/app.ts".to_string(),
                    Some(app_file),
                    None,
                    Some(crate::core::Language::TypeScript),
                ),
                ModuleNode::new(
                    ModuleNodeId::from_raw(99),
                    ModuleNodeKind::File,
                    "src/button.ts".to_string(),
                    Some(button_file),
                    None,
                    Some(crate::core::Language::TypeScript),
                ),
                ModuleNode::new(
                    ModuleNodeId::from_raw(99),
                    ModuleNodeKind::File,
                    "src/tokens.ts".to_string(),
                    Some(token_file),
                    None,
                    Some(crate::core::Language::TypeScript),
                ),
                ModuleNode::new(
                    ModuleNodeId::from_raw(99),
                    ModuleNodeKind::External,
                    "react".to_string(),
                    None,
                    None,
                    Some(crate::core::Language::TypeScript),
                ),
            ],
            vec![
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(99),
                    ModuleNodeId::from_raw(0),
                    ModuleNodeId::from_raw(1),
                    Some(app_import),
                    Some(ResolvedImportId::from_raw(0)),
                    ModuleEdgeKind::Imports,
                    ResolutionStatus::Resolved,
                ),
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(99),
                    ModuleNodeId::from_raw(0),
                    ModuleNodeId::from_raw(3),
                    Some(react_import),
                    Some(ResolvedImportId::from_raw(1)),
                    ModuleEdgeKind::DependsOn,
                    ResolutionStatus::External,
                ),
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(99),
                    ModuleNodeId::from_raw(1),
                    ModuleNodeId::from_raw(2),
                    Some(token_import),
                    Some(ResolvedImportId::from_raw(2)),
                    ModuleEdgeKind::Imports,
                    ResolutionStatus::Resolved,
                ),
            ],
        );

        let graph = ModuleGraphFacts::build(&db);
        assert_eq!(graph.nodes().len(), 4);
        assert_eq!(graph.edges().len(), 3);
        assert_eq!(
            graph.node_for_file(app_file),
            Some(ModuleNodeId::from_raw(0))
        );
        assert_eq!(
            graph
                .nodes_for_package("src/button.ts")
                .map(|node| node.id)
                .collect::<Vec<_>>(),
            vec![ModuleNodeId::from_raw(1)]
        );
        assert_eq!(
            graph
                .edges_from_file(app_file)
                .map(|edge| edge.id)
                .collect::<Vec<_>>(),
            vec![ModuleEdgeId::from_raw(0), ModuleEdgeId::from_raw(1)]
        );
        assert_eq!(
            graph
                .imports_between(app_file, button_file)
                .map(|edge| edge.id)
                .collect::<Vec<_>>(),
            vec![ModuleEdgeId::from_raw(0)]
        );
        assert_eq!(
            graph
                .outgoing(ModuleNodeId::from_raw(0))
                .map(|edge| edge.to)
                .collect::<Vec<_>>(),
            vec![ModuleNodeId::from_raw(1), ModuleNodeId::from_raw(3)]
        );
        assert_eq!(
            graph
                .incoming(ModuleNodeId::from_raw(2))
                .map(|edge| edge.from)
                .collect::<Vec<_>>(),
            vec![ModuleNodeId::from_raw(1)]
        );
        assert_eq!(
            graph.dependency_status(&graph.edges()[1]),
            ResolutionStatus::External
        );
        assert_eq!(
            graph.reachable_from(ModuleNodeId::from_raw(0)),
            vec![
                ModuleNodeId::from_raw(1),
                ModuleNodeId::from_raw(3),
                ModuleNodeId::from_raw(2)
            ]
        );
    }

    #[test]
    fn symbol_sdk_views_query_borrowed_facts_deterministically() {
        let mut db = AnalysisDb::new();
        let app_file = db.add_file(
            PathBuf::from("src/app.ts"),
            "src/app.ts".to_string(),
            "export function Button() { return theme; }\n".to_string(),
        );
        let theme_file = db.add_file(
            PathBuf::from("src/theme.ts"),
            "src/theme.ts".to_string(),
            "export const theme = {};\n".to_string(),
        );
        let button = SymbolId::from_raw(10);
        let theme = SymbolId::from_raw(20);
        let interner = db.stable_key_interner();

        db.replace_symbol_graph_facts(
            vec![
                SymbolFact::new(
                    button,
                    Language::TypeScript,
                    "Button".to_string(),
                    "src/app.ts::Button".to_string(),
                    SymbolKind::Function,
                    SymbolNamespace::Value,
                    Some(app_file),
                    None,
                    Some(ModuleNodeId::from_raw(0)),
                    None,
                    Some(Span::point(app_file, 1, 1)),
                    true,
                    interner.intern("ts|src/app.ts|Button".to_string()),
                    SymbolPrecision::ExactLocal,
                ),
                SymbolFact::new(
                    theme,
                    Language::TypeScript,
                    "theme".to_string(),
                    "src/theme.ts::theme".to_string(),
                    SymbolKind::Constant,
                    SymbolNamespace::Value,
                    Some(theme_file),
                    None,
                    Some(ModuleNodeId::from_raw(1)),
                    None,
                    Some(Span::point(theme_file, 1, 1)),
                    true,
                    interner.intern("ts|src/theme.ts|theme".to_string()),
                    SymbolPrecision::ModuleLinked,
                ),
            ],
            vec![DefinitionFact::new(
                DefinitionId::from_raw(30),
                button,
                Language::TypeScript,
                "Button".to_string(),
                "src/app.ts::Button".to_string(),
                DefinitionKind::Declaration,
                SymbolNamespace::Value,
                Some(app_file),
                None,
                Some(ModuleNodeId::from_raw(0)),
                None,
                Some(Span::point(app_file, 1, 1)),
                true,
                true,
                interner.intern("ts|src/app.ts|definition|Button".to_string()),
                SymbolPrecision::ExactLocal,
            )],
            {
                let mut references = vec![
                    ReferenceFact::new(
                        ReferenceId::from_raw(40),
                        Language::TypeScript,
                        "theme".to_string(),
                        "src/theme.ts::theme".to_string(),
                        ReferenceKind::Read,
                        SymbolNamespace::Value,
                        Some(app_file),
                        None,
                        Some(ModuleNodeId::from_raw(0)),
                        Some(button),
                        Some(Span::point(app_file, 1, 28)),
                        Some(theme),
                        Vec::new(),
                        interner.intern("ts|src/app.ts|reference|theme".to_string()),
                        SymbolResolutionStatus::Resolved,
                        SymbolPrecision::ModuleLinked,
                    ),
                    ReferenceFact::new(
                        ReferenceId::from_raw(50),
                        Language::TypeScript,
                        "missing".to_string(),
                        "missing".to_string(),
                        ReferenceKind::Read,
                        SymbolNamespace::Value,
                        Some(app_file),
                        None,
                        Some(ModuleNodeId::from_raw(0)),
                        Some(button),
                        Some(Span::point(app_file, 1, 35)),
                        None,
                        Vec::new(),
                        interner.intern("ts|src/app.ts|reference|missing".to_string()),
                        SymbolResolutionStatus::Unresolved,
                        SymbolPrecision::Unresolved,
                    ),
                    ReferenceFact::new(
                        ReferenceId::from_raw(60),
                        Language::TypeScript,
                        "ambiguous".to_string(),
                        "ambiguous".to_string(),
                        ReferenceKind::Read,
                        SymbolNamespace::Value,
                        Some(app_file),
                        None,
                        Some(ModuleNodeId::from_raw(0)),
                        Some(button),
                        Some(Span::point(app_file, 1, 44)),
                        None,
                        vec![button, theme],
                        interner.intern("ts|src/app.ts|reference|ambiguous".to_string()),
                        SymbolResolutionStatus::Ambiguous,
                        SymbolPrecision::Ambiguous,
                    ),
                ];
                references.rotate_right(1);
                references
            },
        );

        let symbols = Symbols::build(&db);
        let references = References::build(&db);

        assert_eq!(symbols.all().len(), 2);
        assert_eq!(
            symbols.iter().map(|symbol| symbol.id).collect::<Vec<_>>(),
            vec![button, theme]
        );
        assert!(std::ptr::eq(
            symbols.get(button).unwrap(),
            &symbols.all()[0]
        ));
        assert_eq!(
            symbols
                .for_file(app_file)
                .map(|symbol| symbol.id)
                .collect::<Vec<_>>(),
            vec![button]
        );
        assert_eq!(
            symbols
                .by_name("theme")
                .map(|symbol| symbol.id)
                .collect::<Vec<_>>(),
            vec![theme]
        );
        assert_eq!(
            symbols
                .by_kind(SymbolKind::Function)
                .map(|symbol| symbol.id)
                .collect::<Vec<_>>(),
            vec![button]
        );
        assert_eq!(
            symbols
                .exported_by_name("Button")
                .map(|symbol| symbol.id)
                .collect::<Vec<_>>(),
            vec![button]
        );
        assert_eq!(
            symbols
                .definitions_in_file(app_file)
                .map(|definition| definition.id)
                .collect::<Vec<_>>(),
            vec![DefinitionId::from_raw(30)]
        );
        assert_eq!(
            symbols.definition(button).map(|definition| definition.id),
            Some(DefinitionId::from_raw(30))
        );
        assert_eq!(
            symbols
                .definitions(button)
                .map(|definition| definition.id)
                .collect::<Vec<_>>(),
            vec![DefinitionId::from_raw(30)]
        );
        assert_eq!(
            symbols
                .exported()
                .map(|symbol| symbol.id)
                .collect::<Vec<_>>(),
            vec![button, theme]
        );

        assert_eq!(references.all().len(), 3);
        assert_eq!(
            references
                .iter()
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![
                ReferenceId::from_raw(60),
                ReferenceId::from_raw(40),
                ReferenceId::from_raw(50)
            ]
        );
        assert_eq!(
            references
                .to(theme)
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![ReferenceId::from_raw(40)]
        );
        assert_eq!(
            references
                .resolved()
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![ReferenceId::from_raw(40)]
        );
        assert_eq!(
            references
                .by_name("theme")
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![ReferenceId::from_raw(40)]
        );
        assert_eq!(
            references
                .to_any(symbols.exported_by_name("theme"))
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![ReferenceId::from_raw(40)]
        );
        assert_eq!(
            references
                .for_file(app_file)
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![
                ReferenceId::from_raw(40),
                ReferenceId::from_raw(50),
                ReferenceId::from_raw(60)
            ]
        );
        assert_eq!(
            references
                .unresolved()
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![ReferenceId::from_raw(50)]
        );
        assert_eq!(
            references
                .unresolved_by_name("missing")
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![ReferenceId::from_raw(50)]
        );
        assert_eq!(
            references
                .ambiguous()
                .map(|reference| reference.id)
                .collect::<Vec<_>>(),
            vec![ReferenceId::from_raw(60)]
        );
    }

    fn changeset_fixture() -> ReviewChangeset {
        // `polint review` injects a path-sorted changeset (the git module sorts
        // before injection), so the fixture mirrors that stored order.
        ReviewChangeset {
            files: vec![
                ChangedFile {
                    path: "db/migrations/0001_init.sql".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 8)],
                },
                ChangedFile {
                    path: "src/legacy.go".to_string(),
                    status: ChangeStatus::Deleted,
                    new_line_ranges: vec![],
                },
                ChangedFile {
                    path: "src/router.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(10, 12), (40, 40)],
                },
            ],
        }
    }

    #[test]
    fn changed_files_view_is_empty_on_a_default_db() {
        let db = AnalysisDb::new();
        let changes = ChangedFiles::build(&db);
        assert!(changes.is_empty());
        assert_eq!(changes.iter().count(), 0);
        assert!(!changes.contains_path("src/router.go"));
        assert!(!changes.matches_glob("**/*.go"));
        assert!(changes.lines_for("src/router.go").is_empty());
    }

    #[test]
    fn changed_files_view_reads_injected_changeset() {
        let mut db = AnalysisDb::new();
        db.set_changeset(changeset_fixture());
        let changes = ChangedFiles::build(&db);

        assert!(!changes.is_empty());

        // iter() preserves the stored (path-sorted) order the producer injects.
        let paths: Vec<&str> = changes.iter().map(|file| file.path()).collect();
        assert_eq!(
            paths,
            vec![
                "db/migrations/0001_init.sql",
                "src/legacy.go",
                "src/router.go",
            ]
        );

        // contains_path is exact repo-relative.
        assert!(changes.contains_path("src/router.go"));
        assert!(!changes.contains_path("src/router"));
        assert!(!changes.contains_path("router.go"));

        // matches_glob over any changed path.
        assert!(changes.matches_glob("db/migrations/**"));
        assert!(changes.matches_glob("src/*.go"));
        assert!(!changes.matches_glob("web/**"));

        // lines_for returns new-side ranges; deleted/absent => empty.
        assert_eq!(changes.lines_for("src/router.go"), &[(10, 12), (40, 40)]);
        assert_eq!(changes.lines_for("db/migrations/0001_init.sql"), &[(1, 8)]);
        assert!(changes.lines_for("src/legacy.go").is_empty());
        assert!(changes.lines_for("does/not/exist.go").is_empty());
    }

    #[test]
    fn changed_file_ref_exposes_status_and_predicates() {
        let mut db = AnalysisDb::new();
        db.set_changeset(changeset_fixture());
        let changes = ChangedFiles::build(&db);
        let by_path: std::collections::HashMap<&str, ChangedFileRef<'_>> =
            changes.iter().map(|file| (file.path(), file)).collect();

        let migration = by_path["db/migrations/0001_init.sql"];
        assert_eq!(migration.status(), ChangeStatus::Added);
        assert!(migration.is_added());
        assert!(!migration.is_modified() && !migration.is_deleted() && !migration.is_renamed());
        assert!(migration.matches_glob("db/migrations/**"));
        assert_eq!(migration.lines(), &[(1, 8)]);

        let router = by_path["src/router.go"];
        assert_eq!(router.status(), ChangeStatus::Modified);
        assert!(router.is_modified());
        assert!(!router.is_added());

        let legacy = by_path["src/legacy.go"];
        assert_eq!(legacy.status(), ChangeStatus::Deleted);
        assert!(legacy.is_deleted());
        assert!(legacy.lines().is_empty());
    }

    #[test]
    fn lazy_fact_view_indexes_handle_empty_inputs_and_sparse_ids() {
        let empty = AnalysisDb::new();
        let missing_file = FileId::from_raw(0);
        let missing_fn = FunctionId::from_raw(0);

        assert_eq!(Functions::build(&empty).for_file(missing_file).count(), 0);
        assert_eq!(Imports::build(&empty).for_file(missing_file).count(), 0);
        assert_eq!(
            ResolvedImports::build(&empty)
                .for_file(missing_file)
                .count(),
            0
        );
        assert!(
            ModuleGraphFacts::build(&empty)
                .node_for_file(missing_file)
                .is_none()
        );
        assert_eq!(
            BranchObligations::build(&empty)
                .for_file(missing_file)
                .count(),
            0
        );
        assert_eq!(GoTests::build(&empty).for_file(missing_file).count(), 0);
        assert!(
            GoTests::build(&empty)
                .related_for_file(missing_file)
                .is_empty()
        );
        assert!(FileMetrics::build(&empty).get(missing_file).is_none());
        assert_eq!(
            FunctionMetrics::build(&empty)
                .for_file(missing_file)
                .count(),
            0
        );
        assert!(FunctionMetrics::build(&empty).get(missing_fn).is_none());
        assert_eq!(
            ComplexityMetrics::build(&empty)
                .for_file(missing_file)
                .count(),
            0
        );
        assert!(ComplexityMetrics::build(&empty).get(missing_fn).is_none());
        assert_eq!(Symbols::build(&empty).for_file(missing_file).count(), 0);
        assert_eq!(
            Symbols::build(&empty)
                .definitions_in_file(missing_file)
                .count(),
            0
        );
        assert_eq!(References::build(&empty).for_file(missing_file).count(), 0);
        assert_eq!(
            TsComponents::build(&empty).for_file(missing_file).count(),
            0
        );
        assert_eq!(TsClasses::build(&empty).for_file(missing_file).count(), 0);
        assert_eq!(
            StringLiterals::build(&empty).for_file(missing_file).count(),
            0
        );
        assert_eq!(
            JsxAttributes::build(&empty).for_file(missing_file).count(),
            0
        );
        assert_eq!(GoTypeDecls::build(&empty).for_file(missing_file).count(), 0);

        // Sparse function IDs above `functions().len()` plus extreme outliers.
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/sparse.go"),
            "src/sparse.go".to_string(),
            "package sparse\nfunc sparse() {}\n".to_string(),
        );
        let span = Span::point(file, 2, 1);
        let sparse_fn = FunctionId::from_raw(17);
        let huge_fn = FunctionId::from_raw(1u64 << 40);
        let near_max_fn = FunctionId::from_raw(u64::MAX - 1);
        let absent_fn = FunctionId::from_raw(u64::MAX);
        let invalid_file = FileId::from_raw(u32::MAX);
        db.replace_metric_facts(
            vec![
                FileMetricFact::new(file, Language::Go, 2, 2, 32, 1),
                FileMetricFact::new(invalid_file, Language::Go, 1, 1, 1, 0),
            ],
            vec![
                FunctionMetricFact::new(
                    sparse_fn,
                    file,
                    "sparse".to_string(),
                    span.clone(),
                    Language::Go,
                    1,
                    16,
                ),
                FunctionMetricFact::new(
                    huge_fn,
                    file,
                    "huge".to_string(),
                    span.clone(),
                    Language::Go,
                    2,
                    20,
                ),
                FunctionMetricFact::new(
                    near_max_fn,
                    file,
                    "near_max".to_string(),
                    span.clone(),
                    Language::Go,
                    3,
                    30,
                ),
            ],
            vec![
                ComplexityMetricFact::new(
                    sparse_fn,
                    file,
                    "sparse".to_string(),
                    span.clone(),
                    Language::Go,
                    5,
                ),
                ComplexityMetricFact::new(
                    huge_fn,
                    file,
                    "huge".to_string(),
                    span.clone(),
                    Language::Go,
                    8,
                ),
                ComplexityMetricFact::new(
                    near_max_fn,
                    file,
                    "near_max".to_string(),
                    span.clone(),
                    Language::Go,
                    13,
                ),
            ],
        );

        let interner = db.stable_key_interner();
        db.replace_symbol_graph_facts(
            Vec::new(),
            Vec::new(),
            vec![
                ReferenceFact::new(
                    ReferenceId::from_raw(7),
                    Language::Go,
                    "beta".to_string(),
                    "beta".to_string(),
                    ReferenceKind::Read,
                    SymbolNamespace::Value,
                    Some(file),
                    None,
                    None,
                    None,
                    Some(Span::new(file, 10, 14, 1, 11, 1, 15)),
                    None,
                    Vec::new(),
                    interner.intern("ref|beta".to_string()),
                    SymbolResolutionStatus::Unresolved,
                    SymbolPrecision::Unresolved,
                ),
                ReferenceFact::new(
                    ReferenceId::from_raw(7),
                    Language::Go,
                    "alpha".to_string(),
                    "alpha".to_string(),
                    ReferenceKind::Read,
                    SymbolNamespace::Value,
                    Some(file),
                    None,
                    None,
                    None,
                    Some(Span::new(file, 2, 7, 1, 3, 1, 8)),
                    None,
                    Vec::new(),
                    interner.intern("ref|alpha".to_string()),
                    SymbolResolutionStatus::Unresolved,
                    SymbolPrecision::Unresolved,
                ),
                ReferenceFact::new(
                    ReferenceId::from_raw(2),
                    Language::Go,
                    "first".to_string(),
                    "first".to_string(),
                    ReferenceKind::Read,
                    SymbolNamespace::Value,
                    Some(file),
                    None,
                    None,
                    None,
                    Some(span),
                    None,
                    Vec::new(),
                    interner.intern("ref|first".to_string()),
                    SymbolResolutionStatus::Unresolved,
                    SymbolPrecision::Unresolved,
                ),
            ],
        );

        assert!(FileMetrics::build(&db).get(file).is_some());
        assert!(FileMetrics::build(&db).get(invalid_file).is_none());
        assert_eq!(
            FunctionMetrics::build(&db)
                .get(sparse_fn)
                .map(|m| m.name.as_str()),
            Some("sparse")
        );
        assert_eq!(
            FunctionMetrics::build(&db)
                .get(huge_fn)
                .map(|m| m.name.as_str()),
            Some("huge")
        );
        assert_eq!(
            FunctionMetrics::build(&db)
                .get(near_max_fn)
                .map(|m| m.name.as_str()),
            Some("near_max")
        );
        assert!(FunctionMetrics::build(&db).get(absent_fn).is_none());
        assert_eq!(
            ComplexityMetrics::build(&db)
                .get(sparse_fn)
                .map(|m| m.cyclomatic_complexity),
            Some(5)
        );
        assert_eq!(
            ComplexityMetrics::build(&db)
                .get(huge_fn)
                .map(|m| m.cyclomatic_complexity),
            Some(8)
        );
        assert_eq!(
            ComplexityMetrics::build(&db)
                .get(near_max_fn)
                .map(|m| m.cyclomatic_complexity),
            Some(13)
        );
        assert!(ComplexityMetrics::build(&db).get(absent_fn).is_none());
        assert_eq!(
            References::build(&db)
                .for_file(file)
                .map(|r| (r.id.raw(), r.name.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, "first"), (7, "alpha"), (7, "beta")]
        );
    }

    #[test]
    fn lazy_fact_view_indexes_handle_simultaneous_first_access() {
        let mut db = AnalysisDb::new();
        let go_file = db.add_file(
            PathBuf::from("src/payments/payment.go"),
            "src/payments/payment.go".to_string(),
            "package payments\nfunc Charge() {}\n".to_string(),
        );
        let go_test = db.add_file(
            PathBuf::from("src/payments/payment_test.go"),
            "src/payments/payment_test.go".to_string(),
            "package payments\nfunc TestCharge() {}\n".to_string(),
        );
        let ts_file = db.add_file(
            PathBuf::from("src/web/app.tsx"),
            "src/web/app.tsx".to_string(),
            "export class Box {}\n".to_string(),
        );
        let go_span = Span::point(go_file, 1, 1);
        let test_span = Span::point(go_test, 1, 1);
        let ts_span = Span::point(ts_file, 1, 1);

        let go_fn = db.push_function(FunctionFact::new(
            FunctionId::from_raw(0),
            go_file,
            "Charge".to_string(),
            go_span.clone(),
            Language::Go,
            false,
            true,
            2,
            Vec::new(),
        ));
        let go_pkg = db.push_package(PackageFact::new(
            crate::core::PackageId::from_raw(0),
            go_file,
            "payments".to_string(),
            go_span.clone(),
            Language::Go,
        ));
        let go_import = db.push_import(ImportFact::new(
            crate::core::ImportId::from_raw(0),
            go_file,
            None,
            "fmt".to_string(),
            go_span.clone(),
            Language::Go,
        ));
        db.replace_module_graph_facts(
            vec![ResolvedImportFact::new(
                ResolvedImportId::from_raw(0),
                go_import,
                go_file,
                Some(ModuleNodeId::from_raw(1)),
                ResolutionStatus::External,
                ResolutionPrecision::ExternalPackage,
                None,
            )],
            vec![
                ModuleNode::new(
                    ModuleNodeId::from_raw(0),
                    ModuleNodeKind::File,
                    "src/payments/payment.go".to_string(),
                    Some(go_file),
                    Some(go_pkg),
                    Some(Language::Go),
                ),
                ModuleNode::new(
                    ModuleNodeId::from_raw(1),
                    ModuleNodeKind::External,
                    "fmt".to_string(),
                    None,
                    None,
                    Some(Language::Go),
                ),
            ],
            vec![ModuleEdge::new(
                ModuleEdgeId::from_raw(0),
                ModuleNodeId::from_raw(0),
                ModuleNodeId::from_raw(1),
                Some(go_import),
                Some(ResolvedImportId::from_raw(0)),
                ModuleEdgeKind::DependsOn,
                ResolutionStatus::External,
            )],
        );
        db.set_changeset(ReviewChangeset {
            files: vec![
                ChangedFile {
                    path: "src/web/app.tsx".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                ChangedFile {
                    path: "src/payments/payment.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 2)],
                },
            ],
        });
        db.push_branch(BranchObligation::new(
            crate::core::BranchId::from_raw(0),
            Some(go_fn),
            go_file,
            go_span.clone(),
            "err != nil".to_string(),
            "true".to_string(),
            true,
            "branch".to_string(),
        ));
        db.push_test(TestFact::new(
            go_test,
            None,
            "TestChargeCompanion".to_string(),
            test_span,
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        ));
        db.push_test(TestFact::new(
            go_file,
            Some(go_fn),
            "TestChargeInline".to_string(),
            go_span.clone(),
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        ));
        db.push_ts_component(TsComponentFact::new(
            ts_file,
            None,
            "App".to_string(),
            ts_span.clone(),
        ));
        db.push_ts_class(TsClassFact::new(
            ts_file,
            "Box".to_string(),
            ts_span.clone(),
            true,
            true,
        ));
        db.push_string_literal(StringLiteralFact::new(
            ts_file,
            "hello".to_string(),
            ts_span.clone(),
            Language::Tsx,
        ));
        db.push_jsx_attribute(JsxAttributeFact::new(
            ts_file,
            "aria-label".to_string(),
            Some("hello".to_string()),
            ts_span,
        ));
        db.replace_metric_facts(
            vec![FileMetricFact::new(go_file, Language::Go, 2, 2, 34, 1)],
            vec![FunctionMetricFact::new(
                go_fn,
                go_file,
                "Charge".to_string(),
                go_span.clone(),
                Language::Go,
                1,
                16,
            )],
            vec![ComplexityMetricFact::new(
                go_fn,
                go_file,
                "Charge".to_string(),
                go_span.clone(),
                Language::Go,
                2,
            )],
        );
        let interner = db.stable_key_interner();
        let sym = SymbolId::from_raw(1);
        db.replace_symbol_graph_facts(
            vec![SymbolFact::new(
                sym,
                Language::Go,
                "Charge".to_string(),
                "payments.Charge".to_string(),
                SymbolKind::Function,
                SymbolNamespace::Value,
                Some(go_file),
                None,
                None,
                None,
                Some(go_span.clone()),
                true,
                interner.intern("go|payments|Charge".to_string()),
                SymbolPrecision::ExactLocal,
            )],
            vec![DefinitionFact::new(
                DefinitionId::from_raw(1),
                sym,
                Language::Go,
                "Charge".to_string(),
                "payments.Charge".to_string(),
                DefinitionKind::Declaration,
                SymbolNamespace::Value,
                Some(go_file),
                None,
                None,
                None,
                Some(go_span.clone()),
                true,
                true,
                interner.intern("go|payments|def|Charge".to_string()),
                SymbolPrecision::ExactLocal,
            )],
            vec![ReferenceFact::new(
                ReferenceId::from_raw(1),
                Language::Go,
                "Charge".to_string(),
                "payments.Charge".to_string(),
                ReferenceKind::Call,
                SymbolNamespace::Value,
                Some(go_file),
                None,
                None,
                None,
                Some(go_span),
                Some(sym),
                Vec::new(),
                interner.intern("go|payments|ref|Charge".to_string()),
                SymbolResolutionStatus::Resolved,
                SymbolPrecision::ExactLocal,
            )],
        );
        db.finish_all_fact_meta_insertions();

        let thread_count = 8;
        let barrier = std::sync::Barrier::new(thread_count);
        std::thread::scope(|scope| {
            let db_ref = &db;
            let barrier_ref = &barrier;
            for _ in 0..thread_count {
                scope.spawn(move || {
                    barrier_ref.wait();
                    assert_eq!(
                        Functions::build(db_ref)
                            .for_file(go_file)
                            .map(|f| f.name.as_str())
                            .collect::<Vec<_>>(),
                        vec!["Charge"]
                    );
                    assert_eq!(
                        Imports::build(db_ref)
                            .for_file(go_file)
                            .map(|i| i.path.as_str())
                            .collect::<Vec<_>>(),
                        vec!["fmt"]
                    );
                    assert_eq!(
                        BranchObligations::build(db_ref).for_file(go_file).count(),
                        1
                    );
                    assert_eq!(
                        GoTests::build(db_ref)
                            .related_for_file(go_file)
                            .into_iter()
                            .map(|t| t.name.as_str())
                            .collect::<Vec<_>>(),
                        vec!["TestChargeCompanion", "TestChargeInline"]
                    );
                    assert_eq!(
                        GoTests::build(db_ref)
                            .related_for_file(go_test)
                            .into_iter()
                            .map(|t| t.name.as_str())
                            .collect::<Vec<_>>(),
                        vec!["TestChargeCompanion"]
                    );
                    assert_eq!(
                        FileMetrics::build(db_ref)
                            .get(go_file)
                            .map(|m| m.function_count),
                        Some(1)
                    );
                    assert_eq!(
                        FunctionMetrics::build(db_ref)
                            .get(go_fn)
                            .map(|m| m.name.as_str()),
                        Some("Charge")
                    );
                    assert_eq!(
                        ComplexityMetrics::build(db_ref)
                            .get(go_fn)
                            .map(|m| m.cyclomatic_complexity),
                        Some(2)
                    );
                    assert_eq!(Symbols::build(db_ref).for_file(go_file).count(), 1);
                    assert_eq!(
                        Symbols::build(db_ref).definitions_in_file(go_file).count(),
                        1
                    );
                    assert_eq!(References::build(db_ref).for_file(go_file).count(), 1);
                    assert_eq!(TsComponents::build(db_ref).for_file(ts_file).count(), 1);
                    assert_eq!(TsClasses::build(db_ref).for_file(ts_file).count(), 1);
                    assert_eq!(StringLiterals::build(db_ref).for_file(ts_file).count(), 1);
                    assert_eq!(JsxAttributes::build(db_ref).for_file(ts_file).count(), 1);
                    assert_eq!(
                        ResolvedImports::build(db_ref).by_specifier("fmt").count(),
                        1
                    );
                    assert!(
                        ResolvedImports::build(db_ref)
                            .for_import(go_import)
                            .is_some()
                    );
                    assert_eq!(
                        ModuleGraphFacts::build(db_ref)
                            .nodes_for_package("payments")
                            .count(),
                        1
                    );
                    assert_eq!(
                        ModuleGraphFacts::build(db_ref)
                            .outgoing(ModuleNodeId::from_raw(0))
                            .count(),
                        1
                    );
                    assert_eq!(
                        ModuleGraphFacts::build(db_ref)
                            .incoming(ModuleNodeId::from_raw(1))
                            .count(),
                        1
                    );
                    assert_eq!(
                        ModuleGraphFacts::build(db_ref).reachable_from(ModuleNodeId::from_raw(0)),
                        vec![ModuleNodeId::from_raw(1)]
                    );
                    assert!(ChangedFiles::build(db_ref).contains_path("src/payments/payment.go"));
                    assert_eq!(
                        ChangedFiles::build(db_ref).lines_for("src/payments/payment.go"),
                        &[(1, 2)]
                    );
                });
            }
        });
    }

    #[test]
    fn go_tests_related_for_file_reflects_mutations_in_database_order() {
        let mut db = AnalysisDb::new();
        let prod = db.add_file(
            PathBuf::from("src/orders/order.go"),
            "src/orders/order.go".to_string(),
            "package orders\n".to_string(),
        );
        let test_a = db.add_file(
            PathBuf::from("src/orders/a_test.go"),
            "src/orders/a_test.go".to_string(),
            "package orders\n".to_string(),
        );
        db.push_test(TestFact::new(
            test_a,
            None,
            "TestA1".to_string(),
            Span::point(test_a, 1, 1),
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        ));
        db.push_test(TestFact::new(
            prod,
            None,
            "TestInline".to_string(),
            Span::point(prod, 1, 1),
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        ));

        assert_eq!(
            GoTests::build(&db)
                .related_for_file(prod)
                .into_iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestA1", "TestInline"]
        );

        let test_b = db.add_file(
            PathBuf::from("src/orders/b_test.go"),
            "src/orders/b_test.go".to_string(),
            "package orders\n".to_string(),
        );
        db.push_test(TestFact::new(
            test_b,
            None,
            "TestB1".to_string(),
            Span::point(test_b, 1, 1),
            Vec::new(),
            1,
            0,
            Vec::new(),
            0,
        ));

        assert_eq!(
            GoTests::build(&db)
                .related_for_file(prod)
                .into_iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestA1", "TestInline", "TestB1"]
        );
        assert_eq!(
            GoTests::build(&db)
                .related_for_file(test_b)
                .into_iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TestB1"]
        );
    }

    fn naive_by_specifier<'a>(db: &'a AnalysisDb, specifier: &str) -> Vec<&'a ResolvedImportFact> {
        db.resolved_imports()
            .iter()
            .filter(|resolved| {
                db.imports()
                    .iter()
                    .find(|import| import.id == resolved.import)
                    .is_some_and(|import| import.path == specifier)
            })
            .collect()
    }

    fn naive_for_import(db: &AnalysisDb, import: ImportId) -> Option<&ResolvedImportFact> {
        db.resolved_imports()
            .iter()
            .find(|resolved| resolved.import == import)
    }

    fn naive_nodes_for_package<'a>(db: &'a AnalysisDb, package_name: &str) -> Vec<&'a ModuleNode> {
        db.module_nodes()
            .iter()
            .filter(|node| {
                node.label == package_name
                    || node
                        .package
                        .and_then(|pkg| db.packages().iter().find(|cand| cand.id == pkg))
                        .is_some_and(|pkg| pkg.name == package_name)
            })
            .collect()
    }

    fn naive_outgoing(db: &AnalysisDb, node: ModuleNodeId) -> Vec<&ModuleEdge> {
        db.module_edges()
            .iter()
            .filter(|edge| edge.from == node)
            .collect()
    }

    fn naive_incoming(db: &AnalysisDb, node: ModuleNodeId) -> Vec<&ModuleEdge> {
        db.module_edges()
            .iter()
            .filter(|edge| edge.to == node)
            .collect()
    }

    fn naive_edges_from_file(db: &AnalysisDb, file: FileId) -> Vec<&ModuleEdge> {
        let node = db.module_node_for_file(file).map(|n| n.id);
        db.module_edges()
            .iter()
            .filter(|edge| node.is_some_and(|id| edge.from == id))
            .collect()
    }

    fn naive_imports_between(db: &AnalysisDb, from: FileId, to: FileId) -> Vec<&ModuleEdge> {
        let from_node = db.module_node_for_file(from).map(|n| n.id);
        let to_node = db.module_node_for_file(to).map(|n| n.id);
        db.module_edges()
            .iter()
            .filter(|edge| {
                from_node.is_some_and(|id| edge.from == id)
                    && to_node.is_some_and(|id| edge.to == id)
            })
            .collect()
    }

    fn naive_reachable_from(db: &AnalysisDb, node: ModuleNodeId) -> Vec<ModuleNodeId> {
        let mut seen = std::collections::BTreeSet::new();
        let mut queue = std::collections::VecDeque::new();
        let mut reachable = Vec::new();
        seen.insert(node);
        queue.push_back(node);
        while let Some(current) = queue.pop_front() {
            for edge in naive_outgoing(db, current) {
                if !matches!(
                    edge.status,
                    ResolutionStatus::Resolved | ResolutionStatus::External
                ) {
                    continue;
                }
                if seen.insert(edge.to) {
                    reachable.push(edge.to);
                    queue.push_back(edge.to);
                }
            }
        }
        reachable
    }

    fn assert_ptrs_eq<T>(actual: Vec<&T>, expected: Vec<&T>) {
        assert_eq!(actual.len(), expected.len());
        for (left, right) in actual.into_iter().zip(expected) {
            assert!(std::ptr::eq(left, right));
        }
    }

    #[test]
    fn checked_dense_id_index_handles_identity_out_of_order_duplicates_and_outliers() {
        let dense = [0u64, 1, 2, 3, 4];
        let dense_idx = CheckedDenseIdIndex::build(dense.len(), &dense, |&v| v);
        assert!(matches!(dense_idx, CheckedDenseIdIndex::Identity));
        for (i, &val) in dense.iter().enumerate() {
            assert_eq!(dense_idx.get(val, &dense), Some(&dense[i]));
        }
        assert_eq!(dense_idx.get(5, &dense), None);
        assert_eq!(dense_idx.get(u64::MAX, &dense), None);

        let huge = 1u64 << 40;
        let tricky = [
            (2u64, "first-two"),
            (0u64, "zero"),
            (2u64, "second-two"),
            (huge, "first-huge"),
            (huge, "second-huge"),
            (u64::MAX - 1, "near-max"),
        ];
        let tricky_idx = CheckedDenseIdIndex::build(3, &tricky, |row| row.0);
        assert!(matches!(tricky_idx, CheckedDenseIdIndex::Table { .. }));
        assert_eq!(tricky_idx.get(2, &tricky), Some(&(2, "first-two")));
        assert_eq!(tricky_idx.get(0, &tricky), Some(&(0, "zero")));
        assert_eq!(tricky_idx.get(huge, &tricky), Some(&(huge, "first-huge")));
        assert_eq!(
            tricky_idx.get(u64::MAX - 1, &tricky),
            Some(&(u64::MAX - 1, "near-max"))
        );
        assert_eq!(tricky_idx.get(1, &tricky), None);
        assert_eq!(tricky_idx.get(u64::MAX, &tricky), None);
    }

    #[test]
    fn module_graph_and_resolved_import_indexes_match_naive_scans_on_complex_graphs() {
        let statuses = [
            ResolutionStatus::Resolved,
            ResolutionStatus::External,
            ResolutionStatus::Unresolved,
            ResolutionStatus::Dynamic,
            ResolutionStatus::Unsupported,
            ResolutionStatus::SetupMissing,
        ];
        let specifiers = ["react", "./shared", "./cycle", "./dup", "missing/pkg"];

        let mut seed = 0x5EED_CAFE_1234_5678_u64;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed
        };

        for case in 0..16 {
            let mut db = AnalysisDb::new();
            let file_count = 6 + (case % 5);
            let mut files = Vec::with_capacity(file_count);
            for i in 0..file_count {
                let path = format!("src/mod_{i}.go");
                files.push(db.add_file(PathBuf::from(&path), path, "package app\n".to_string()));
            }

            let mut pkg_ids = Vec::new();
            for i in 0..4 {
                let name = if i % 2 == 0 {
                    format!("pkg_{}", i / 2)
                } else {
                    format!("src/mod_{i}.go")
                };
                pkg_ids.push(db.push_package(PackageFact::new(
                    crate::core::PackageId::from_raw(99),
                    files[i % file_count],
                    name,
                    Span::point(files[i % file_count], 1, 1),
                    Language::Go,
                )));
            }

            let import_count = 14 + (case % 9);
            let mut import_ids = Vec::with_capacity(import_count);
            for i in 0..import_count {
                let file = files[(next_u64() as usize) % file_count];
                let spec = specifiers[(next_u64() as usize) % (specifiers.len() - 1)];
                import_ids.push(db.push_import(ImportFact::new(
                    ImportId::from_raw(999),
                    file,
                    None,
                    spec.to_string(),
                    Span::point(file, (i as u32) + 1, 1),
                    Language::Go,
                )));
            }

            let node_count = file_count + 4;
            let mut nodes = Vec::with_capacity(node_count);
            for i in 0..node_count {
                let file = (i < file_count).then(|| files[i]);
                let package = match i % 4 {
                    0 => Some(pkg_ids[i % pkg_ids.len()]),
                    1 => Some(crate::core::PackageId::from_raw(99_999)), // missing package ID
                    _ => None,
                };
                let label = if let Some(f) = file {
                    db.path_for(f)
                } else if i == file_count {
                    "pkg_0".to_string() // label equals package name
                } else {
                    format!("ext_{i}")
                };
                nodes.push(ModuleNode::new(
                    ModuleNodeId::from_raw(i as u64),
                    if file.is_some() {
                        ModuleNodeKind::File
                    } else {
                        ModuleNodeKind::External
                    },
                    label,
                    file,
                    package,
                    Some(Language::Go),
                ));
            }

            // Include normal, duplicate, missing-import, and out-of-order resolved rows.
            let mut resolved_rows = Vec::new();
            for i in 0..(import_count + 3) {
                let import = if i < import_count {
                    import_ids[(import_count - 1 - i) % import_count]
                } else if i == import_count {
                    import_ids[0] // duplicate ImportId
                } else if i == import_count + 1 {
                    ImportId::from_raw(888_888) // missing ImportId
                } else {
                    ImportId::from_raw(u64::MAX) // extreme missing ImportId
                };
                let from_file = files[i % file_count];
                let status = statuses[(next_u64() as usize) % statuses.len()];
                let target_node = matches!(
                    status,
                    ResolutionStatus::Resolved | ResolutionStatus::External
                )
                .then(|| ModuleNodeId::from_raw((next_u64() as usize % node_count) as u64));
                resolved_rows.push(ResolvedImportFact::new(
                    ResolvedImportId::from_raw(i as u64),
                    import,
                    from_file,
                    target_node,
                    status,
                    ResolutionPrecision::ExactFile,
                    None,
                ));
            }

            // Build edges with cycles, self-edges, duplicates, disconnected nodes, and mixed statuses.
            let mut edges = Vec::new();
            let edge_count = 32 + (case % 17);
            for i in 0..edge_count {
                let from = if i == 0 {
                    ModuleNodeId::from_raw(0)
                } else if i == 1 {
                    ModuleNodeId::from_raw(1)
                } else {
                    ModuleNodeId::from_raw((next_u64() as usize % (node_count - 1)) as u64)
                };
                let to = if i == 0 {
                    // Self-edge on node 0
                    ModuleNodeId::from_raw(0)
                } else if i == 1 {
                    // Back-edge creating cycle 0 <-> 1
                    ModuleNodeId::from_raw(0)
                } else {
                    ModuleNodeId::from_raw((next_u64() as usize % (node_count - 1)) as u64)
                };
                let status = if i < 2 {
                    ResolutionStatus::Resolved
                } else {
                    statuses[(next_u64() as usize) % statuses.len()]
                };
                edges.push(ModuleEdge::new(
                    ModuleEdgeId::from_raw(i as u64),
                    from,
                    to,
                    None,
                    None,
                    ModuleEdgeKind::Imports,
                    status,
                ));
            }
            // Add parallel edges between 0 -> 2 with Unresolved followed by Resolved.
            edges.push(ModuleEdge::new(
                ModuleEdgeId::from_raw(edges.len() as u64),
                ModuleNodeId::from_raw(0),
                ModuleNodeId::from_raw(2),
                None,
                None,
                ModuleEdgeKind::Imports,
                ResolutionStatus::Unresolved,
            ));
            edges.push(ModuleEdge::new(
                ModuleEdgeId::from_raw(edges.len() as u64),
                ModuleNodeId::from_raw(0),
                ModuleNodeId::from_raw(2),
                None,
                None,
                ModuleEdgeKind::Imports,
                ResolutionStatus::Resolved,
            ));

            db.replace_module_graph_facts(resolved_rows, nodes, edges);

            let resolved = ResolvedImports::build(&db);
            let graph = ModuleGraphFacts::build(&db);

            for spec in specifiers {
                assert_ptrs_eq(
                    resolved.by_specifier(spec).collect(),
                    naive_by_specifier(&db, spec),
                );
            }
            for &id in &import_ids {
                let actual = resolved.for_import(id);
                let expected = naive_for_import(&db, id);
                assert_eq!(actual.is_some(), expected.is_some());
                if let (Some(a), Some(e)) = (actual, expected) {
                    assert!(std::ptr::eq(a, e));
                }
            }
            assert!(resolved.for_import(ImportId::from_raw(777_777)).is_none());
            assert!(
                resolved
                    .for_import(ImportId::from_raw(u64::MAX - 3))
                    .is_none()
            );

            for name in ["pkg_0", "pkg_1", "src/mod_1.go", "ext_7", "does-not-exist"] {
                assert_ptrs_eq(
                    graph.nodes_for_package(name).collect(),
                    naive_nodes_for_package(&db, name),
                );
            }
            for &f in &files {
                assert_ptrs_eq(
                    graph.edges_from_file(f).collect(),
                    naive_edges_from_file(&db, f),
                );
                for &g in &files {
                    assert_ptrs_eq(
                        graph.imports_between(f, g).collect(),
                        naive_imports_between(&db, f, g),
                    );
                }
            }
            assert_eq!(graph.edges_from_file(FileId::from_raw(999)).count(), 0);
            assert_eq!(
                graph
                    .imports_between(files[0], FileId::from_raw(999))
                    .count(),
                0
            );

            for raw in 0..(node_count as u64 + 2) {
                let node = ModuleNodeId::from_raw(raw);
                assert_ptrs_eq(graph.outgoing(node).collect(), naive_outgoing(&db, node));
                assert_ptrs_eq(graph.incoming(node).collect(), naive_incoming(&db, node));
                assert_eq!(graph.reachable_from(node), naive_reachable_from(&db, node));
            }
            let absent = ModuleNodeId::from_raw(u64::MAX);
            assert_eq!(graph.outgoing(absent).count(), 0);
            assert_eq!(graph.incoming(absent).count(), 0);
            assert!(graph.reachable_from(absent).is_empty());
        }
    }

    #[test]
    fn module_graph_sparse_and_outlier_node_ids_fall_back_safely_without_bitmap_oom() {
        let mut db = AnalysisDb::new();
        let huge_a = ModuleNodeId::from_raw(1u64 << 42);
        let huge_b = ModuleNodeId::from_raw(u64::MAX - 1);
        let huge_c = ModuleNodeId::from_raw(u64::MAX);
        // Directly populate edges referencing huge IDs not in module_nodes (not remapped).
        db.replace_module_graph_facts(
            Vec::new(),
            Vec::new(),
            vec![
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(0),
                    huge_a,
                    huge_a,
                    None,
                    None,
                    ModuleEdgeKind::Imports,
                    ResolutionStatus::Resolved,
                ),
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(1),
                    huge_a,
                    huge_b,
                    None,
                    None,
                    ModuleEdgeKind::Imports,
                    ResolutionStatus::Unresolved,
                ),
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(2),
                    huge_a,
                    huge_b,
                    None,
                    None,
                    ModuleEdgeKind::Imports,
                    ResolutionStatus::External,
                ),
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(3),
                    huge_b,
                    huge_c,
                    None,
                    None,
                    ModuleEdgeKind::Imports,
                    ResolutionStatus::Resolved,
                ),
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(4),
                    huge_c,
                    huge_a,
                    None,
                    None,
                    ModuleEdgeKind::Imports,
                    ResolutionStatus::Resolved,
                ),
            ],
        );

        let graph = ModuleGraphFacts::build(&db);
        assert!(
            db.module_edges_outgoing_index()
                .dense_endpoint_len()
                .is_none()
        );
        assert_eq!(graph.outgoing(huge_a).count(), 3);
        assert_eq!(graph.incoming(huge_b).count(), 2);
        assert_eq!(graph.reachable_from(huge_a), vec![huge_b, huge_c]);
        assert_eq!(graph.reachable_from(huge_b), vec![huge_c, huge_a]);
        assert_eq!(graph.reachable_from(huge_c), vec![huge_a, huge_b]);
        assert!(graph.reachable_from(ModuleNodeId::from_raw(7)).is_empty());
    }

    #[test]
    fn changed_files_lookup_preserves_unsorted_iteration_and_first_match_semantics() {
        let mut db = AnalysisDb::new();
        let unsorted = ReviewChangeset {
            files: vec![
                ChangedFile {
                    path: "z/file.ts".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(3, 4)],
                },
                ChangedFile {
                    path: "a/file.ts".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                ChangedFile {
                    path: "z/file.ts".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(99, 100)],
                },
                ChangedFile {
                    path: "m/deleted.ts".to_string(),
                    status: ChangeStatus::Deleted,
                    new_line_ranges: vec![],
                },
            ],
        };
        db.set_changeset(unsorted);

        let changes = ChangedFiles::build(&db);
        // Iteration MUST stay in stored order.
        let iter_paths = changes.iter().map(|entry| entry.path()).collect::<Vec<_>>();
        assert_eq!(
            iter_paths,
            vec!["z/file.ts", "a/file.ts", "z/file.ts", "m/deleted.ts"]
        );
        assert!(changes.contains_path("z/file.ts"));
        assert!(changes.contains_path("a/file.ts"));
        assert!(changes.contains_path("m/deleted.ts"));
        assert!(!changes.contains_path("missing.ts"));
        assert_eq!(changes.lines_for("z/file.ts"), &[(3, 4)]);
        assert_eq!(changes.lines_for("a/file.ts"), &[(1, 1)]);
        assert!(changes.lines_for("m/deleted.ts").is_empty());
        assert!(changes.lines_for("missing.ts").is_empty());

        // Replacing the changeset atomically updates lookup state.
        db.set_changeset(ReviewChangeset {
            files: vec![ChangedFile {
                path: "only/new.go".to_string(),
                status: ChangeStatus::Added,
                new_line_ranges: vec![(7, 9)],
            }],
        });
        let updated = ChangedFiles::build(&db);
        assert!(!updated.contains_path("z/file.ts"));
        assert!(updated.contains_path("only/new.go"));
        assert_eq!(updated.lines_for("only/new.go"), &[(7, 9)]);
    }

    #[test]
    fn source_files_in_scope_and_matching_globs_match_free_functions_with_large_allow_set() {
        let mut db = AnalysisDb::new();
        for i in 0..20 {
            let path = format!("src/file_{i}.ts");
            db.add_file(
                PathBuf::from(&path),
                path,
                "export const x = 1;\n".to_string(),
            );
        }
        db.add_file(
            PathBuf::from("src/generated/out.ts"),
            "src/generated/out.ts".to_string(),
            "export const g = 1;\n".to_string(),
        );
        db.add_file(
            PathBuf::from("other/file.ts"),
            "other/file.ts".to_string(),
            "export const o = 1;\n".to_string(),
        );

        let options = RuleOptions {
            files: vec!["./src/**/*.ts".to_string()],
            allow_files: vec!["**/generated/**".to_string()],
            // > 8 entries exercises the hashed ExactAllowSet branch.
            allow: (0..12).map(|i| format!("src/file_{i}.ts")).collect(),
            ..RuleOptions::default()
        };

        let files = SourceFiles::build(&db);
        let in_scope = files
            .in_scope(&options)
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>();
        let expected_in_scope = files
            .iter()
            .filter(|file| crate::sdk::scope::file_in_scope(&options, &file.relative_path))
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(in_scope, expected_in_scope);

        let matching = files
            .matching_globs(&options)
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>();
        let expected_matching = files
            .iter()
            .filter(|file| crate::sdk::scope::file_matches_globs(&options, &file.relative_path))
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(matching, expected_matching);
        assert!(matching.len() > in_scope.len());
    }

    #[test]
    fn source_files_by_path_preserves_order_and_handles_sorted_unsorted_and_duplicates() {
        let mut sorted_db = AnalysisDb::new();
        sorted_db.add_file(
            PathBuf::from("a.go"),
            "a.go".to_string(),
            "package a\n".to_string(),
        );
        sorted_db.add_file(
            PathBuf::from("b.go"),
            "b.go".to_string(),
            "package b1\n".to_string(),
        );
        sorted_db.add_file(
            PathBuf::from("b.go"),
            "b.go".to_string(),
            "package b2\n".to_string(),
        );
        sorted_db.add_file(PathBuf::from("c.go"), "c.go".to_string(), String::new());
        let sorted = SourceFiles::build(&sorted_db);
        assert_eq!(
            sorted.by_path("a.go").map(|file| file.source.as_ref()),
            Some("package a\n")
        );
        assert_eq!(
            sorted.by_path("b.go").map(|file| file.source.as_ref()),
            Some("package b1\n")
        );
        assert_eq!(
            sorted.by_path("c.go").map(|file| file.source.as_ref()),
            Some("")
        );
        assert!(sorted.by_path("missing.go").is_none());

        let mut unsorted_db = AnalysisDb::new();
        unsorted_db.add_file(
            PathBuf::from("z.ts"),
            "z.ts".to_string(),
            "export const z1 = 1;\n".to_string(),
        );
        unsorted_db.add_file(
            PathBuf::from("a.ts"),
            "a.ts".to_string(),
            "export const a = 1;\n".to_string(),
        );
        unsorted_db.add_file(
            PathBuf::from("z.ts"),
            "z.ts".to_string(),
            "export const z2 = 2;\n".to_string(),
        );
        let unsorted = SourceFiles::build(&unsorted_db);
        let iter_order = unsorted
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(iter_order, vec!["z.ts", "a.ts", "z.ts"]);
        assert_eq!(
            unsorted.by_path("z.ts").map(|file| file.source.as_ref()),
            Some("export const z1 = 1;\n")
        );
        assert_eq!(
            unsorted.by_path("a.ts").map(|file| file.source.as_ref()),
            Some("export const a = 1;\n")
        );
        assert!(unsorted.by_path("other.ts").is_none());
    }

    #[test]
    fn changed_file_ref_is_copy_and_source_lookup_enforces_exact_availability() {
        fn assert_copy<T: Copy>() {}
        assert_copy::<ChangedFileRef<'_>>();

        let mut db = AnalysisDb::new();
        db.add_file(
            PathBuf::from("src/added.go"),
            "src/added.go".to_string(),
            "package added\n".to_string(),
        );
        db.add_file(
            PathBuf::from("src/deleted.go"),
            "src/deleted.go".to_string(),
            "package stale\n".to_string(),
        );
        db.add_file(
            PathBuf::from("src/empty.go"),
            "src/empty.go".to_string(),
            String::new(),
        );
        db.add_file(
            PathBuf::from("src/renamed_new.go"),
            "src/renamed_new.go".to_string(),
            "package renamed\n".to_string(),
        );
        db.add_file(
            PathBuf::from("src/unchanged.go"),
            "src/unchanged.go".to_string(),
            "package unchanged\n".to_string(),
        );

        // Without a changeset (`polint check`), ChangedFiles is empty and source() is None.
        let check_changes = ChangedFiles::build(&db);
        assert!(check_changes.is_empty());
        assert_eq!(check_changes.source("src/added.go"), None);

        db.set_changeset(ReviewChangeset {
            files: vec![
                ChangedFile {
                    path: "db/migrations/0001.sql".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                ChangedFile {
                    path: "src/added.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                ChangedFile {
                    path: "src/deleted.go".to_string(),
                    status: ChangeStatus::Deleted,
                    new_line_ranges: vec![],
                },
                ChangedFile {
                    path: "src/empty.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![],
                },
                ChangedFile {
                    path: "src/excluded.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 2)],
                },
                ChangedFile {
                    path: "src/renamed_new.go".to_string(),
                    status: ChangeStatus::Renamed,
                    new_line_ranges: vec![(1, 1)],
                },
            ],
        });

        let changes = ChangedFiles::build(&db);
        let refs: Vec<ChangedFileRef<'_>> = changes.iter().collect();
        assert_eq!(refs.len(), 6);
        let copied = refs[1];
        let also_copied = copied;
        assert_eq!(copied.source(), Some("package added\n"));
        assert_eq!(also_copied.source(), Some("package added\n"));

        for entry in &refs {
            assert_eq!(entry.source(), changes.source(entry.path()));
        }
        assert_eq!(changes.source("db/migrations/0001.sql"), None);
        assert_eq!(changes.source("src/added.go"), Some("package added\n"));
        assert_eq!(changes.source("src/deleted.go"), None);
        assert_eq!(changes.source("src/empty.go"), Some(""));
        assert_eq!(changes.source("src/excluded.go"), None);
        assert_eq!(
            changes.source("src/renamed_new.go"),
            Some("package renamed\n")
        );
        // Unchanged file in SourceFiles must NOT be returned by ChangedFiles::source().
        assert_eq!(changes.source("src/unchanged.go"), None);
        assert!(
            SourceFiles::build(&db)
                .by_path("src/unchanged.go")
                .is_some()
        );
    }
}
