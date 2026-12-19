use crate::analysis_api::{
    DefinitionKind, FactDatabase, FactFamily, ModuleNode, ReferenceKind, ResolutionStatus,
    ResolvedImportFact, SourceFile, SymbolKind, SymbolNamespace, SymbolPrecision,
    stable_key_from_parts,
};
use crate::analysis_neutral::symbol_graph::{
    LanguageCapabilitySupport, LanguageSymbolOutput, SymbolCapabilityStatus, SymbolGraphRequest,
    model::{DefinitionDraft, ReferenceDraft, SymbolDraft, SymbolGraphBuilder},
    semantic::{
        AliasFact, AliasId, AliasKind, ExportFact, ExportId, ExportKind, NamespaceMemberCallFact,
        ResolutionFact, ResolutionId, ResolutionStepKind, ScopeFact, ScopeId, ScopeKind,
        SemanticImportFact, SemanticImportId, SemanticImportKind, SemanticIndexBuilder,
        SemanticIndexOutput, SemanticStatus, StableExportId, StableExportIdentity,
        ValueFunctionFact, ValueFunctionKind,
    },
    stable_id::{StableReferenceKey, StableSymbolKey},
};
use crate::internal_core::{
    Diagnostic, DiagnosticRange as TextRange, FileId, Language, ModuleNodeId, Span, StableKeyId,
    SymbolId as PolintSymbolId,
};
use crate::ts::parse::parse_ts_file;
use crate::ts::sealed_bindings::{bindings_written_by_block_functions, dynamic_scope};
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, AssignmentTarget, BindingIdentifier, BindingPattern, Declaration,
    ExportDefaultDeclarationKind, Expression, ImportDeclarationSpecifier, ImportOrExportKind,
    ModuleExportName, Program, Statement, VariableDeclarationKind,
};
use oxc_semantic::{
    AstNodes, Reference, ReferenceFlags, ReferenceId as OxcReferenceId, Scoping, SemanticBuilder,
    SymbolFlags, SymbolId as OxcSymbolId,
};
use oxc_span::GetSpan;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

/// Request passed by the composition root to the TypeScript/JavaScript symbol adapter.
#[derive(Debug, Clone)]
pub struct TsSymbolOptions {
    pub request: SymbolGraphRequest,
    pub resolved_imports: Vec<ResolvedImportFact>,
    pub module_nodes: Vec<ModuleNode>,
}

const TS_SYMBOL_GRAPH_CAPABILITIES: &[&str] = &["symbols", "references"];
#[derive(Debug, Clone)]
struct TsFileSymbolSummary {
    file: FileId,
    import_aliases: Vec<ImportAlias>,
    exports: BTreeMap<String, Vec<PolintSymbolId>>,
    re_exports: Vec<ReExport>,
    namespace_member_calls: Vec<NamespaceMemberCall>,
}

impl TsFileSymbolSummary {
    fn new(file: FileId) -> Self {
        Self {
            file,
            import_aliases: Vec::new(),
            exports: BTreeMap::new(),
            re_exports: Vec::new(),
            namespace_member_calls: Vec::new(),
        }
    }
}

/// A call `ns.name(...)` whose callee is a member of a namespace import
/// binding. A module namespace object is immutable, so the member is the
/// binding `name` exported by the imported module.
#[derive(Debug, Clone)]
struct NamespaceMemberCall {
    /// Index of the namespace import in the file's import aliases.
    alias: usize,
    property: String,
    property_span: Span,
    /// The call site's span, as call-site facts record it.
    call_span: Span,
}

/// An `export ... from "m"` statement: the names it forwards are bindings of
/// another module, so they never appear in the declaring file's local exports.
#[derive(Debug, Clone)]
struct ReExport {
    import_path: String,
    import_source_span: Span,
    kind: ReExportKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReExportKind {
    /// `export { imported as exported } from "m"`.
    Named { exported: String, imported: String },
    /// `export * from "m"`: every non-default name of `m`.
    Star,
    /// `export * as exported from "m"`: a namespace object, not a declaration.
    StarAs { exported: String },
}

/// Bound on re-export hops followed while linking an import alias.
const MAX_RE_EXPORT_HOPS: usize = 8;
/// Bound on (module, name) lookups spent linking one import alias. Exceeding
/// it leaves the alias unresolved rather than linked on a partial search.
const MAX_RE_EXPORT_LOOKUPS: usize = 512;

#[derive(Debug, Clone)]
struct ImportAlias {
    file: FileId,
    language: Language,
    file_key: String,
    import_path: String,
    import_source_span: Span,
    local_name: String,
    local_span: Span,
    target: ImportAliasTarget,
    namespace: SymbolNamespace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ImportAliasTarget {
    Named(String),
    Default,
    Namespace,
}

pub fn derive_ts_symbols(
    builder: &mut SymbolGraphBuilder,
    db: &dyn FactDatabase,
    options: TsSymbolOptions,
) -> LanguageSymbolOutput {
    let interner_handle = db.stable_key_interner();
    let interner = &interner_handle;
    let files = ts_files(db);
    if files.is_empty() {
        return LanguageSymbolOutput::default();
    }

    let mut output = LanguageSymbolOutput::default();
    let requests_symbols = options.request.symbols;
    let requests_references = options.request.references;
    let languages = files
        .iter()
        .map(|file| file.language)
        .collect::<BTreeSet<_>>();
    for language in languages {
        output
            .capability_support
            .extend(supported_language_support(options.request, language));
    }

    if !requests_symbols && !requests_references {
        return output;
    }

    // Each file is parsed and analyzed once on a worker thread with a private
    // stable-key interner; the extracted symbols, references, and semantic rows
    // are then folded into the shared interner and builder in path order.
    let extracted = files
        .par_iter()
        .with_min_len(if SourceFile::small_batch(&files) {
            files.len().max(1)
        } else {
            1
        })
        .map(|file| extract_ts_file_symbols(file, requests_references))
        .collect::<Vec<_>>();
    let mut summaries = Vec::with_capacity(extracted.len());
    for file_data in extracted {
        summaries.push(commit_extracted_ts_file_symbols(
            interner,
            builder,
            &mut output,
            file_data,
        ));
    }
    if requests_references {
        add_import_alias_references(
            builder,
            db,
            &options.resolved_imports,
            &options.module_nodes,
            &summaries,
        );
    }

    output
}

fn ts_files(db: &dyn FactDatabase) -> Vec<&SourceFile> {
    let mut files = db
        .files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    files
}

fn supported_language_support(
    request: SymbolGraphRequest,
    language: Language,
) -> Vec<LanguageCapabilitySupport> {
    TS_SYMBOL_GRAPH_CAPABILITIES
        .iter()
        .filter(|capability| {
            (**capability == "symbols" && request.symbols)
                || (**capability == "references" && request.references)
        })
        .map(|capability| LanguageCapabilitySupport {
            capability: (*capability).to_string(),
            language,
            status: SymbolCapabilityStatus::Supported,
            reason: None,
            hint: None,
        })
        .collect()
}

struct ExtractedTsSymbol {
    draft: SymbolDraft,
    export_names: Vec<String>,
    definitions: Vec<DefinitionDraft>,
}

struct ExtractedTsFileSymbols {
    file: FileId,
    diagnostics: Vec<Diagnostic>,
    semantic: Option<(SemanticIndexOutput, crate::internal_core::StableKeyInterner)>,
    import_aliases: Vec<ImportAlias>,
    re_exports: Vec<ReExport>,
    namespace_member_calls: Vec<NamespaceMemberCall>,
    symbols: Vec<ExtractedTsSymbol>,
    resolved_references: Vec<(usize, ReferenceDraft)>,
    unresolved_references: Vec<ReferenceDraft>,
}

impl ExtractedTsFileSymbols {
    fn catastrophic(file: FileId) -> Self {
        Self {
            file,
            diagnostics: Vec::new(),
            semantic: None,
            import_aliases: Vec::new(),
            re_exports: Vec::new(),
            namespace_member_calls: Vec::new(),
            symbols: Vec::new(),
            resolved_references: Vec::new(),
            unresolved_references: Vec::new(),
        }
    }
}

/// Parses and extracts one file's semantic index, symbols, definitions, and
/// references in a single pass with a task-local stable-key interner.
fn extract_ts_file_symbols(file: &SourceFile, requests_references: bool) -> ExtractedTsFileSymbols {
    let source = file.source.as_ref();
    let allocator = Allocator::default();
    let parsed = parse_ts_file(&allocator, file);
    // Parser diagnostics are emitted only by the primary ts adapter.

    if parsed.is_catastrophic() {
        return ExtractedTsFileSymbols::catastrophic(file.id);
    }
    let symbol_precision = if parsed.fully_parsed {
        SymbolPrecision::ExactLocal
    } else {
        SymbolPrecision::Unsupported
    };

    let import_aliases = collect_import_aliases(file, source, parsed.program());
    let re_exports = collect_re_exports(file, parsed.program());
    let semantic_return = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(parsed.program());
    let diagnostics = oxc_diagnostics(file, &semantic_return.errors, "semantic/ts");

    let semantic = semantic_return.semantic;
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let local_interner = crate::internal_core::StableKeyInterner::default();
    let semantic_index = derive_ts_semantic_index(
        &local_interner,
        file,
        source,
        parsed.program(),
        scoping,
        nodes,
        requests_references,
    );

    let export_names = collect_export_names(parsed.program(), scoping);
    let parameter_symbols = collect_parameter_symbols(nodes);
    let namespace_member_calls = if requests_references {
        collect_namespace_member_calls(file, source, scoping, nodes, &import_aliases)
    } else {
        Vec::new()
    };

    let mut symbol_indices = BTreeMap::<OxcSymbolId, usize>::new();
    let mut oxc_symbols = scoping.symbol_ids().collect::<Vec<_>>();
    oxc_symbols.sort_by(|left, right| {
        let left_span = scoping.symbol_span(*left);
        let right_span = scoping.symbol_span(*right);
        (
            left_span.start,
            left_span.end,
            scoping.symbol_name(*left),
            left.index(),
        )
            .cmp(&(
                right_span.start,
                right_span.end,
                scoping.symbol_name(*right),
                right.index(),
            ))
    });

    let mut symbols = Vec::with_capacity(oxc_symbols.len());
    for oxc_symbol in oxc_symbols {
        let name = scoping.symbol_name(oxc_symbol).to_string();
        let flags = scoping.symbol_flags(oxc_symbol);
        let kind = symbol_kind(flags, parameter_symbols.contains(&oxc_symbol));
        let namespace = symbol_namespace(flags);
        let owner_chain = owner_chain(scoping, nodes, scoping.symbol_scope_id(oxc_symbol));
        let qualified_name = qualified_name(&file.relative_path, &owner_chain, &name);
        let primary_span = span_from_oxc(file, scoping.symbol_span(oxc_symbol));
        let is_exported = export_names.contains_key(&oxc_symbol);

        let draft = SymbolDraft {
            language: file.language,
            name: name.clone(),
            qualified_name: qualified_name.clone(),
            kind,
            namespace,
            file: Some(file.id),
            package: None,
            module: None,
            owner: None,
            module_key: None,
            package_key: None,
            file_key: Some(file.relative_path.clone()),
            owner_chain,
            primary_span: Some(primary_span),
            is_exported,
            precision: symbol_precision,
        };
        let symbol_export_names = export_names
            .get(&oxc_symbol)
            .map(|names| names.iter().cloned().collect())
            .unwrap_or_default();
        let definitions = collect_symbol_definitions(
            file,
            scoping,
            oxc_symbol,
            name,
            qualified_name,
            namespace,
            is_exported,
        );
        let sym_index = symbols.len();
        symbols.push(ExtractedTsSymbol {
            draft,
            export_names: symbol_export_names,
            definitions,
        });
        symbol_indices.insert(oxc_symbol, sym_index);
    }

    let (resolved_references, unresolved_references) = if requests_references {
        collect_ts_references(file, source, scoping, nodes, &symbol_indices)
    } else {
        (Vec::new(), Vec::new())
    };

    ExtractedTsFileSymbols {
        file: file.id,
        diagnostics,
        semantic: Some((semantic_index, local_interner)),
        import_aliases,
        re_exports,
        namespace_member_calls,
        symbols,
        resolved_references,
        unresolved_references,
    }
}

fn remap_semantic_index_stable_keys(output: &mut SemanticIndexOutput, remap: &[StableKeyId]) {
    let map = |id: &mut StableKeyId| {
        *id = remap[id.0 as usize];
    };
    for scope in &mut output.scopes {
        map(&mut scope.stable_key);
    }
    for import in &mut output.semantic_imports {
        map(&mut import.stable_key);
    }
    for export in &mut output.exports {
        map(&mut export.stable_key);
    }
    for alias in &mut output.aliases {
        map(&mut alias.source_symbol_stable_key);
        for target in &mut alias.target_symbol_stable_keys {
            map(target);
        }
        map(&mut alias.stable_key);
    }
    for resolution in &mut output.resolutions {
        map(&mut resolution.source_stable_key);
        for target in &mut resolution.target_stable_keys {
            map(target);
        }
        map(&mut resolution.stable_key);
    }
    for generated in &mut output.generated_symbols {
        map(&mut generated.symbol_stable_key);
        map(&mut generated.source_stable_key);
        map(&mut generated.stable_key);
    }
    for export in &mut output.stable_exports {
        map(&mut export.symbol_stable_key);
        map(&mut export.stable_key);
    }
}

fn commit_extracted_ts_file_symbols(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SymbolGraphBuilder,
    output: &mut LanguageSymbolOutput,
    extracted: ExtractedTsFileSymbols,
) -> TsFileSymbolSummary {
    let Some((mut semantic_index, local_interner)) = extracted.semantic else {
        return TsFileSymbolSummary::new(extracted.file);
    };
    let remap = interner.absorb_local(local_interner);
    remap_semantic_index_stable_keys(&mut semantic_index, &remap);
    output.diagnostics.extend(extracted.diagnostics);
    output.semantic.extend(semantic_index);
    output
        .semantic
        .namespace_member_calls
        .extend(
            extracted
                .namespace_member_calls
                .iter()
                .map(|call| NamespaceMemberCallFact {
                    call: call.call_span.clone(),
                    property: call.property_span.clone(),
                }),
        );

    let mut summary = TsFileSymbolSummary {
        file: extracted.file,
        import_aliases: extracted.import_aliases,
        exports: BTreeMap::new(),
        re_exports: extracted.re_exports,
        namespace_member_calls: extracted.namespace_member_calls,
    };

    let mut polint_ids = Vec::with_capacity(extracted.symbols.len());
    for sym in extracted.symbols {
        let symbol = builder.add_symbol(sym.draft);
        polint_ids.push(symbol);
        for export_name in sym.export_names {
            summary.exports.entry(export_name).or_default().push(symbol);
        }
        for definition in sym.definitions {
            builder.add_definition(symbol, definition);
        }
    }

    for (sym_index, draft) in extracted.resolved_references {
        builder.add_reference(polint_ids[sym_index], draft);
    }
    for draft in extracted.unresolved_references {
        builder.add_unresolved_reference(draft);
    }

    summary
}

fn derive_ts_semantic_index(
    interner: &crate::internal_core::StableKeyInterner,
    file: &SourceFile,
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    requests_references: bool,
) -> SemanticIndexOutput {
    let mut builder = SemanticIndexBuilder::new();
    let mut ids_by_stable_key = BTreeMap::<StableKeyId, ScopeId>::new();
    let export_symbol_stable_keys =
        export_symbol_stable_keys(file, source, program, scoping, nodes);

    for scope_id in scoping.scope_descendants_from_root() {
        let node_id = scoping.get_node_id(scope_id);
        let kind = scope_kind_for_ast(nodes.kind(node_id));
        let stable_key = scope_stable_key(interner, file, scoping, nodes, scope_id);
        if ids_by_stable_key.contains_key(&stable_key) {
            continue;
        }
        let parent = scoping.scope_parent_id(scope_id).and_then(|parent| {
            let parent_key = scope_stable_key(interner, file, scoping, nodes, parent);
            ids_by_stable_key.get(&parent_key).copied()
        });
        let id = builder.add_scope(
            interner,
            ScopeFact {
                id: ScopeId(0),
                language: file.language,
                file: Some(file.id),
                package: None,
                module: None,
                parent,
                scope_path: scope_path_for_scope(file, scoping, nodes, scope_id),
                kind,
                stable_key,
                status: SemanticStatus::Resolved,
            },
        );
        ids_by_stable_key.insert(stable_key, id);
    }

    let module_scope_id = ids_by_stable_key
        .get(&scope_stable_key(
            interner,
            file,
            scoping,
            nodes,
            scoping.root_scope_id(),
        ))
        .copied();
    let mut semantic_nodes = nodes
        .iter_enumerated()
        .filter_map(|(node_id, node)| {
            let kind = semantic_scope_kind_for_ast(node.kind())?;
            let span = node.kind().span();
            Some((span.start, span.end, node_id, kind))
        })
        .collect::<Vec<_>>();
    semantic_nodes.sort_by_key(|(start, end, _, kind)| (*start, *end, *kind));
    let semantic_parents = semantic_scope_parents(nodes);

    for (_, _, node_id, kind) in semantic_nodes {
        let scope_path = scope_path_for_node(file, nodes, &semantic_parents, node_id);
        let stable_key = ScopeFact::stable_key_for(
            interner,
            file.language,
            &scope_path,
            Some(file.relative_path.clone()),
            None,
            None,
            (kind, SemanticStatus::Resolved),
        );
        if ids_by_stable_key.contains_key(&stable_key) {
            continue;
        }
        let parent = nearest_semantic_scope_parent(
            interner,
            file,
            nodes,
            &semantic_parents,
            node_id,
            &ids_by_stable_key,
        )
        .or(module_scope_id);
        let id = builder.add_scope(
            interner,
            ScopeFact {
                id: ScopeId(0),
                language: file.language,
                file: Some(file.id),
                package: None,
                module: None,
                parent,
                scope_path,
                kind,
                stable_key,
                status: SemanticStatus::Resolved,
            },
        );
        ids_by_stable_key.insert(stable_key, id);
    }

    add_ts_semantic_import_export_rows(
        interner,
        &mut builder,
        file,
        source,
        program,
        module_scope_id,
        &export_symbol_stable_keys,
    );
    if requests_references {
        add_ts_semantic_resolution_rows(interner, &mut builder, file, source, scoping, nodes);
    }
    add_ts_value_function_rows(&mut builder, file, program, scoping, nodes);

    builder.finish(interner)
}

/// Records the functions a binding can hold, keyed by the binding symbol.
///
/// A variable gets a [`ValueFunctionKind::Literal`] row when its initializer is
/// the function or arrow expression itself; calls, conditionals, wrappers and
/// type assertions around it are not followed. `const` bindings always
/// qualify. `let`/`var` bindings qualify only when they are declared once and
/// never written. A top-level `let`/`var` also needs import or export syntax in
/// the file: without it the file may run as a classic script, whose global
/// bindings other scripts can reassign.
///
/// Each function declaration or named function expression gets an
/// [`ValueFunctionKind::Implementation`] or [`ValueFunctionKind::Signature`]
/// row from its own body, provided its symbol is never written and every
/// declaration of the symbol is a function, interface or namespace. A class
/// declaration or named class expression gets the same row for the class,
/// which is the function a `new` of it runs, provided its symbol is never
/// written and every declaration is the class, an interface or a namespace;
/// an ambient (`declare`) class gets a signature row. A variable initialized
/// with a class expression gets a literal row as for a function. Class
/// decorators can replace the constructor, so those bindings stay open.
///
/// A `let`, `var` or function binding that a block-level function declaration
/// overwrites gets no row: see [`bindings_written_by_block_functions`].
///
/// A binding a direct `eval` can reach gets no row, and a file with a `with`
/// statement gets no rows at all: an eval can write a binding its call can see
/// or declare a `var` that shadows one, and a `with` body can see an object
/// property instead of the binding, neither through a reference Oxc sees. See
/// [`dynamic_scope`].
fn add_ts_value_function_rows(
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    program: &Program<'_>,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
) {
    let dynamic = dynamic_scope(program, scoping, nodes);
    if dynamic.whole_file() {
        return;
    }
    let root_is_module_scope = program.body.iter().any(Statement::is_module_declaration);
    let written_by_block_functions = bindings_written_by_block_functions(scoping, nodes);
    for node in nodes.iter() {
        let (symbol, function_span, kind) = match node.kind() {
            AstKind::VariableDeclarator(declarator) => {
                let BindingPattern::BindingIdentifier(binding) = &declarator.id else {
                    continue;
                };
                let Some(symbol) = binding.symbol_id.get() else {
                    continue;
                };
                let function_span = match &declarator.init {
                    Some(Expression::ArrowFunctionExpression(function)) => function.span,
                    Some(Expression::FunctionExpression(function)) => function.span,
                    Some(Expression::ClassExpression(class)) if class.decorators.is_empty() => {
                        class.span
                    }
                    _ => continue,
                };
                let single_value = match declarator.kind {
                    VariableDeclarationKind::Const => true,
                    VariableDeclarationKind::Let | VariableDeclarationKind::Var => {
                        scoping.symbol_redeclarations(symbol).is_empty()
                            && !scoping.symbol_is_mutated(symbol)
                            && !written_by_block_functions.contains(&symbol)
                            && (root_is_module_scope
                                || scoping.symbol_scope_id(symbol) != scoping.root_scope_id())
                    }
                    VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing => false,
                };
                if !single_value {
                    continue;
                }
                (symbol, function_span, ValueFunctionKind::Literal)
            }
            AstKind::Function(function) => {
                let Some(symbol) = function.id.as_ref().and_then(|id| id.symbol_id.get()) else {
                    continue;
                };
                if scoping.symbol_is_mutated(symbol)
                    || written_by_block_functions.contains(&symbol)
                    || !only_function_declarations(scoping, nodes, symbol)
                {
                    continue;
                }
                let kind = if function.body.is_some() {
                    ValueFunctionKind::Implementation
                } else {
                    ValueFunctionKind::Signature
                };
                (symbol, function.span, kind)
            }
            AstKind::Class(class) if class.decorators.is_empty() => {
                let Some(symbol) = class.id.as_ref().and_then(|id| id.symbol_id.get()) else {
                    continue;
                };
                if scoping.symbol_is_mutated(symbol)
                    || written_by_block_functions.contains(&symbol)
                    || !only_class_declarations(scoping, nodes, symbol)
                {
                    continue;
                }
                let kind = if class.declare {
                    ValueFunctionKind::Signature
                } else {
                    ValueFunctionKind::Implementation
                };
                (symbol, class.span, kind)
            }
            _ => continue,
        };
        if dynamic.reaches(symbol) {
            continue;
        }
        builder.add_value_function(ValueFunctionFact {
            binding: span_from_oxc(file, scoping.symbol_span(symbol)),
            function: span_from_oxc(file, function_span),
            kind,
        });
    }
}

/// Whether every declaration of `symbol` is a function, or a type-side
/// interface or namespace merged with one, so no variable, parameter, class
/// or import shares the binding.
fn only_function_declarations(
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    symbol: OxcSymbolId,
) -> bool {
    scoping.symbol_declarations(symbol).all(|declaration| {
        matches!(
            nodes.kind(declaration),
            AstKind::Function(_)
                | AstKind::TSInterfaceDeclaration(_)
                | AstKind::TSModuleDeclaration(_)
        )
    })
}

/// Whether every declaration of `symbol` is a class, or a type-side interface
/// or namespace merged with one.
fn only_class_declarations(scoping: &Scoping, nodes: &AstNodes<'_>, symbol: OxcSymbolId) -> bool {
    scoping.symbol_declarations(symbol).all(|declaration| {
        matches!(
            nodes.kind(declaration),
            AstKind::Class(_)
                | AstKind::TSInterfaceDeclaration(_)
                | AstKind::TSModuleDeclaration(_)
        )
    })
}

fn export_symbol_stable_keys(
    file: &SourceFile,
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
) -> BTreeMap<String, String> {
    let export_names = collect_export_names(program, scoping);
    let parameter_symbols = collect_parameter_symbols(nodes);
    let mut keys = BTreeMap::new();

    for (oxc_symbol, export_names) in export_names {
        let key =
            ts_symbol_stable_key(file, source, scoping, nodes, oxc_symbol, &parameter_symbols);
        for export_name in export_names {
            keys.insert(export_name, key.clone());
        }
    }

    keys
}

fn ts_symbol_stable_key(
    file: &SourceFile,
    source: &str,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    oxc_symbol: OxcSymbolId,
    parameter_symbols: &BTreeSet<OxcSymbolId>,
) -> String {
    ts_symbol_stable_key_input(file, source, scoping, nodes, oxc_symbol, parameter_symbols)
        .stable_key()
}

fn ts_symbol_stable_key_input(
    file: &SourceFile,
    _source: &str,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    oxc_symbol: OxcSymbolId,
    parameter_symbols: &BTreeSet<OxcSymbolId>,
) -> StableSymbolKey {
    let name = scoping.symbol_name(oxc_symbol).to_string();
    let flags = scoping.symbol_flags(oxc_symbol);
    let kind = symbol_kind(flags, parameter_symbols.contains(&oxc_symbol));
    let namespace = symbol_namespace(flags);
    let owner_chain = owner_chain(scoping, nodes, scoping.symbol_scope_id(oxc_symbol));
    let primary_span = span_from_oxc(file, scoping.symbol_span(oxc_symbol));

    StableSymbolKey::new(
        file.language,
        None,
        None,
        Some(file.relative_path.clone()),
        owner_chain,
        namespace,
        kind,
        name,
        Some(primary_span),
    )
}

fn add_ts_semantic_import_export_rows(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    source: &str,
    program: &Program<'_>,
    module_scope: Option<ScopeId>,
    export_symbol_stable_keys: &BTreeMap<String, String>,
) {
    for statement in &program.body {
        match statement {
            Statement::ImportDeclaration(import) => {
                add_import_declaration_rows(interner, builder, file, module_scope, import);
            }
            Statement::ExportNamedDeclaration(export) => {
                add_export_named_rows(
                    interner,
                    builder,
                    file,
                    module_scope,
                    export_symbol_stable_keys,
                    export,
                );
            }
            Statement::ExportDefaultDeclaration(export) => {
                add_export_row(
                    interner,
                    builder,
                    file,
                    module_scope,
                    "default".to_string(),
                    SymbolNamespace::Value,
                    ExportKind::Default,
                    export_symbol_stable_keys.get("default").cloned(),
                    SemanticStatus::Resolved,
                );
                collect_commonjs_from_export_default(
                    interner,
                    builder,
                    file,
                    source,
                    module_scope,
                    export,
                );
            }
            Statement::ExportAllDeclaration(export) => {
                add_export_row(
                    interner,
                    builder,
                    file,
                    module_scope,
                    module_export_source_name(export.source.value.as_str()),
                    SymbolNamespace::Module,
                    ExportKind::StarReexport,
                    None,
                    SemanticStatus::Unresolved,
                );
                add_alias_row(
                    interner,
                    builder,
                    file,
                    "export:*".to_string(),
                    vec![format!("module:{}", export.source.value.as_str())],
                    AliasKind::ReExport,
                    SemanticStatus::Unresolved,
                );
            }
            Statement::ExpressionStatement(statement) => {
                collect_commonjs_from_expression(
                    interner,
                    builder,
                    file,
                    source,
                    module_scope,
                    &statement.expression,
                );
            }
            Statement::VariableDeclaration(variable) => {
                for declarator in &variable.declarations {
                    if let Some(init) = &declarator.init {
                        collect_commonjs_from_expression(
                            interner,
                            builder,
                            file,
                            source,
                            module_scope,
                            init,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn add_import_declaration_rows(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    module_scope: Option<ScopeId>,
    import: &oxc_ast::ast::ImportDeclaration<'_>,
) {
    let import_path = import.source.value.to_string();
    let status = import_status_for_path(&import_path);
    let Some(specifiers) = &import.specifiers else {
        add_import_row(
            interner,
            builder,
            file,
            module_scope,
            import_path,
            None,
            None,
            SymbolNamespace::Module,
            SemanticImportKind::SideEffect,
            status,
        );
        return;
    };

    for specifier in specifiers {
        match specifier {
            ImportDeclarationSpecifier::ImportDefaultSpecifier(default) => {
                let local_name = default.local.name.to_string();
                add_import_row(
                    interner,
                    builder,
                    file,
                    module_scope,
                    import_path.clone(),
                    Some(local_name.clone()),
                    Some("default".to_string()),
                    SymbolNamespace::Value,
                    SemanticImportKind::StaticDefault,
                    status,
                );
                add_import_lookup_rows(interner, builder, file, &local_name, &import_path, status);
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(namespace) => {
                let local_name = namespace.local.name.to_string();
                add_import_row(
                    interner,
                    builder,
                    file,
                    module_scope,
                    import_path.clone(),
                    Some(local_name.clone()),
                    Some("*".to_string()),
                    SymbolNamespace::Namespace,
                    SemanticImportKind::StaticNamespace,
                    status,
                );
                add_import_lookup_rows(interner, builder, file, &local_name, &import_path, status);
            }
            ImportDeclarationSpecifier::ImportSpecifier(named) => {
                let is_type_import = matches!(import.import_kind, ImportOrExportKind::Type)
                    || matches!(named.import_kind, ImportOrExportKind::Type);
                let local_name = named.local.name.to_string();
                add_import_row(
                    interner,
                    builder,
                    file,
                    module_scope,
                    import_path.clone(),
                    Some(local_name.clone()),
                    Some(module_export_name_text(&named.imported)),
                    if is_type_import {
                        SymbolNamespace::Type
                    } else {
                        SymbolNamespace::Value
                    },
                    if is_type_import {
                        SemanticImportKind::TypeOnly
                    } else {
                        SemanticImportKind::StaticNamed
                    },
                    status,
                );
                add_alias_row(
                    interner,
                    builder,
                    file,
                    format!("import:{local_name}"),
                    Vec::new(),
                    if is_type_import {
                        AliasKind::TypeOnly
                    } else {
                        AliasKind::Import
                    },
                    status,
                );
                add_import_lookup_rows(interner, builder, file, &local_name, &import_path, status);
            }
        }
    }
}

fn add_export_named_rows(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    module_scope: Option<ScopeId>,
    export_symbol_stable_keys: &BTreeMap<String, String>,
    export: &oxc_ast::ast::ExportNamedDeclaration<'_>,
) {
    if let Some(source) = &export.source {
        for specifier in &export.specifiers {
            add_export_row(
                interner,
                builder,
                file,
                module_scope,
                module_export_name_text(&specifier.exported),
                SymbolNamespace::Module,
                ExportKind::Namespace,
                None,
                SemanticStatus::Unresolved,
            );
            add_alias_row(
                interner,
                builder,
                file,
                format!("reexport:{}", module_export_name_text(&specifier.exported)),
                vec![format!(
                    "{}:{}",
                    source.value.as_str(),
                    module_export_name_text(&specifier.local)
                )],
                AliasKind::ReExport,
                SemanticStatus::Unresolved,
            );
        }
        return;
    }

    if let Some(declaration) = &export.declaration {
        let mut declarations = Vec::new();
        collect_declaration_symbols(declaration, &mut declarations);
        for (_, name) in declarations {
            add_export_row(
                interner,
                builder,
                file,
                module_scope,
                name.clone(),
                SymbolNamespace::Value,
                ExportKind::Named,
                export_symbol_stable_keys.get(&name).cloned(),
                SemanticStatus::Resolved,
            );
        }
    }
    for specifier in &export.specifiers {
        let export_name = module_export_name_text(&specifier.exported);
        add_export_row(
            interner,
            builder,
            file,
            module_scope,
            export_name.clone(),
            SymbolNamespace::Value,
            ExportKind::Named,
            export_symbol_stable_keys.get(&export_name).cloned(),
            SemanticStatus::Resolved,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "semantic import rows mirror the normalized internal fact fields"
)]
fn add_import_row(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    scope: Option<ScopeId>,
    import_path: String,
    local_name: Option<String>,
    imported_name: Option<String>,
    namespace: SymbolNamespace,
    kind: SemanticImportKind,
    status: SemanticStatus,
) -> SemanticImportId {
    let stable_key = ts_semantic_import_stable_key(
        interner,
        file,
        &import_path,
        local_name.as_deref(),
        imported_name.as_deref(),
        namespace,
        (kind, status),
    );
    builder.add_semantic_import(
        interner,
        SemanticImportFact {
            id: SemanticImportId(0),
            language: file.language,
            file: Some(file.id),
            package: None,
            module: None,
            scope,
            import_path,
            local_name,
            imported_name,
            namespace,
            kind,
            stable_key,
            status,
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "semantic export rows mirror the normalized internal fact fields"
)]
fn add_export_row(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    scope: Option<ScopeId>,
    export_name: String,
    namespace: SymbolNamespace,
    kind: ExportKind,
    symbol_stable_key: Option<String>,
    status: SemanticStatus,
) -> ExportId {
    let stable_key = ts_export_stable_key(interner, file, &export_name, namespace, kind, status);
    let export = builder.add_export_identity(
        interner,
        ExportFact {
            id: ExportId(0),
            language: file.language,
            file: Some(file.id),
            package: None,
            module: None,
            scope,
            symbol: None,
            export_name: export_name.clone(),
            namespace,
            kind,
            stable_key,
            status,
        },
    );
    if status == SemanticStatus::Resolved
        && matches!(
            kind,
            ExportKind::Named | ExportKind::Default | ExportKind::Namespace
        )
        && let Some(symbol_stable_key) = symbol_stable_key
    {
        add_stable_export_identity(
            interner,
            builder,
            file,
            export,
            &export_name,
            namespace,
            (symbol_stable_key, status),
        );
    }
    export
}

fn add_alias_row(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    source_symbol_stable_key_text: String,
    target_symbol_stable_keys: Vec<String>,
    kind: AliasKind,
    status: SemanticStatus,
) -> AliasId {
    let stable_key = ts_alias_stable_key(
        interner,
        file,
        &source_symbol_stable_key_text,
        &target_symbol_stable_keys,
        kind,
        status,
    );
    builder.add_alias(
        interner,
        AliasFact {
            id: AliasId(0),
            language: file.language,
            file: Some(file.id),
            package: None,
            module: None,
            source_symbol_stable_key: interner.intern(source_symbol_stable_key_text),
            target_symbol_stable_keys: target_symbol_stable_keys
                .into_iter()
                .map(|key| interner.intern(key))
                .collect(),
            kind,
            stable_key,
            status,
        },
    )
}

fn add_resolution_row(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    source_stable_key_text: String,
    target_stable_keys: Vec<String>,
    step: ResolutionStepKind,
    status: SemanticStatus,
) -> ResolutionId {
    let stable_key = ts_resolution_stable_key(
        interner,
        file,
        &source_stable_key_text,
        &target_stable_keys,
        step,
        status,
    );
    builder.add_resolution(
        interner,
        ResolutionFact {
            id: ResolutionId(0),
            language: file.language,
            file: Some(file.id),
            package: None,
            module: None,
            source_stable_key: interner.intern(source_stable_key_text),
            target_stable_keys: target_stable_keys
                .into_iter()
                .map(|key| interner.intern(key))
                .collect(),
            step,
            stable_key,
            status,
        },
    )
}

fn add_import_lookup_rows(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    local_name: &str,
    import_path: &str,
    status: SemanticStatus,
) {
    let source = format!("{}::import::{local_name}", file.relative_path);
    add_resolution_row(
        interner,
        builder,
        file,
        source.clone(),
        Vec::new(),
        ResolutionStepKind::ImportAliasLookup,
        status,
    );
    add_resolution_row(
        interner,
        builder,
        file,
        source,
        vec![format!("module:{import_path}")],
        ResolutionStepKind::ModuleLookup,
        status,
    );
}

fn add_stable_export_identity(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    export: ExportId,
    export_name: &str,
    namespace: SymbolNamespace,
    pair: (String, SemanticStatus),
) -> StableExportId {
    let (symbol_stable_key, status) = pair;
    builder.add_stable_export(
        interner,
        StableExportIdentity {
            id: StableExportId(0),
            export,
            language: file.language,
            package_key: None,
            module_key: Some(file.relative_path.clone()),
            export_name: export_name.to_string(),
            namespace,
            symbol_stable_key: interner.intern(symbol_stable_key),
            generated_discriminator: Some("native".to_string()),
            stable_key: interner.intern(""),
            status,
        },
    )
}

fn ts_semantic_import_stable_key(
    interner: &crate::internal_core::StableKeyInterner,
    file: &SourceFile,
    import_path: &str,
    local_name: Option<&str>,
    imported_name: Option<&str>,
    namespace: SymbolNamespace,
    pair: (SemanticImportKind, SemanticStatus),
) -> StableKeyId {
    let (kind, status) = pair;
    stable_key_from_parts(
        interner,
        FactFamily::SemanticImport,
        &[
            ("language", format!("{:?}", file.language)),
            ("file", file.relative_path.clone()),
            ("import_path", import_path.to_string()),
            ("local_name", local_name.unwrap_or("<none>").to_string()),
            (
                "imported_name",
                imported_name.unwrap_or("<none>").to_string(),
            ),
            ("namespace", format!("{namespace:?}")),
            ("kind", format!("{kind:?}")),
            ("status", format!("{status:?}")),
        ],
    )
}

fn ts_export_stable_key(
    interner: &crate::internal_core::StableKeyInterner,
    file: &SourceFile,
    export_name: &str,
    namespace: SymbolNamespace,
    kind: ExportKind,
    status: SemanticStatus,
) -> StableKeyId {
    stable_key_from_parts(
        interner,
        FactFamily::Export,
        &[
            ("language", format!("{:?}", file.language)),
            ("file", file.relative_path.clone()),
            ("export_name", export_name.to_string()),
            ("namespace", format!("{namespace:?}")),
            ("kind", format!("{kind:?}")),
            ("status", format!("{status:?}")),
        ],
    )
}

fn ts_alias_stable_key(
    interner: &crate::internal_core::StableKeyInterner,
    file: &SourceFile,
    source_symbol_stable_key: &str,
    target_symbol_stable_keys: &[String],
    kind: AliasKind,
    status: SemanticStatus,
) -> StableKeyId {
    let mut targets = target_symbol_stable_keys.to_vec();
    targets.sort();
    targets.dedup();
    stable_key_from_parts(
        interner,
        FactFamily::Alias,
        &[
            ("language", format!("{:?}", file.language)),
            ("file", file.relative_path.clone()),
            ("source", source_symbol_stable_key.to_string()),
            ("targets", targets.join("\n")),
            ("kind", format!("{kind:?}")),
            ("status", format!("{status:?}")),
        ],
    )
}

fn ts_resolution_stable_key(
    interner: &crate::internal_core::StableKeyInterner,
    file: &SourceFile,
    source_stable_key: &str,
    target_stable_keys: &[String],
    step: ResolutionStepKind,
    status: SemanticStatus,
) -> StableKeyId {
    let joined;
    let targets = match target_stable_keys {
        [] => "",
        [only] => only.as_str(),
        many => {
            let mut keys = many.iter().map(String::as_str).collect::<Vec<_>>();
            keys.sort_unstable();
            keys.dedup();
            joined = keys.join("\n");
            &joined
        }
    };
    stable_key_from_parts(
        interner,
        FactFamily::Resolution,
        &[
            ("language", format!("{:?}", file.language).as_str()),
            ("file", file.relative_path.as_str()),
            ("source", source_stable_key),
            ("targets", targets),
            ("step", &format!("{step:?}")),
            ("status", &format!("{status:?}")),
        ],
    )
}

fn collect_commonjs_from_export_default(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    source: &str,
    module_scope: Option<ScopeId>,
    export: &oxc_ast::ast::ExportDefaultDeclaration<'_>,
) {
    if let ExportDefaultDeclarationKind::CallExpression(call) = &export.declaration {
        collect_commonjs_from_call(interner, builder, file, source, module_scope, call);
    }
}

fn collect_commonjs_from_expression(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    source: &str,
    module_scope: Option<ScopeId>,
    expression: &Expression<'_>,
) {
    match expression {
        Expression::CallExpression(call) => {
            collect_commonjs_from_call(interner, builder, file, source, module_scope, call);
            for argument in &call.arguments {
                if let Some(expression) = argument.as_expression() {
                    collect_commonjs_from_expression(
                        interner,
                        builder,
                        file,
                        source,
                        module_scope,
                        expression,
                    );
                }
            }
        }
        Expression::ImportExpression(import) => {
            let (import_path, status) = match &import.source {
                Expression::StringLiteral(path) => (
                    path.value.to_string(),
                    import_status_for_path(path.value.as_str()),
                ),
                _ => ("<dynamic>".to_string(), SemanticStatus::Dynamic),
            };
            add_import_row(
                interner,
                builder,
                file,
                module_scope,
                import_path,
                None,
                None,
                SymbolNamespace::Module,
                SemanticImportKind::DynamicImport,
                status,
            );
        }
        Expression::AssignmentExpression(assignment) => {
            if let Some(kind) = commonjs_export_kind(&assignment.left) {
                add_export_row(
                    interner,
                    builder,
                    file,
                    module_scope,
                    commonjs_export_name(&assignment.left),
                    SymbolNamespace::Value,
                    kind,
                    None,
                    SemanticStatus::Unsupported,
                );
            }
            collect_commonjs_from_expression(
                interner,
                builder,
                file,
                source,
                module_scope,
                &assignment.right,
            );
        }
        Expression::AwaitExpression(expression) => {
            collect_commonjs_from_expression(
                interner,
                builder,
                file,
                source,
                module_scope,
                &expression.argument,
            );
        }
        Expression::ParenthesizedExpression(expression) => {
            collect_commonjs_from_expression(
                interner,
                builder,
                file,
                source,
                module_scope,
                &expression.expression,
            );
        }
        Expression::TSAsExpression(expression) => {
            collect_commonjs_from_expression(
                interner,
                builder,
                file,
                source,
                module_scope,
                &expression.expression,
            );
        }
        Expression::TSSatisfiesExpression(expression) => {
            collect_commonjs_from_expression(
                interner,
                builder,
                file,
                source,
                module_scope,
                &expression.expression,
            );
        }
        Expression::TSNonNullExpression(expression) => {
            collect_commonjs_from_expression(
                interner,
                builder,
                file,
                source,
                module_scope,
                &expression.expression,
            );
        }
        Expression::TSTypeAssertion(expression) => {
            collect_commonjs_from_expression(
                interner,
                builder,
                file,
                source,
                module_scope,
                &expression.expression,
            );
        }
        _ => {
            let _ = source;
        }
    }
}

fn collect_commonjs_from_call(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    _source: &str,
    module_scope: Option<ScopeId>,
    call: &oxc_ast::ast::CallExpression<'_>,
) {
    if callee_text(&call.callee).as_deref() != Some("require") {
        return;
    }
    let (import_path, status) = match call.arguments.first() {
        Some(Argument::StringLiteral(path)) => (
            path.value.to_string(),
            import_status_for_path(path.value.as_str()),
        ),
        _ => ("<dynamic>".to_string(), SemanticStatus::Dynamic),
    };
    add_import_row(
        interner,
        builder,
        file,
        module_scope,
        import_path,
        None,
        None,
        SymbolNamespace::Module,
        SemanticImportKind::CommonJsRequire,
        status,
    );
}

fn commonjs_export_kind(target: &AssignmentTarget<'_>) -> Option<ExportKind> {
    match target {
        AssignmentTarget::StaticMemberExpression(member)
            if expression_text(&member.object).as_deref() == Some("module")
                && member.property.name == "exports" =>
        {
            Some(ExportKind::CommonJsModuleExports)
        }
        AssignmentTarget::StaticMemberExpression(member)
            if expression_text(&member.object).as_deref() == Some("exports") =>
        {
            Some(ExportKind::CommonJsExportsProperty)
        }
        _ => None,
    }
}

fn commonjs_export_name(target: &AssignmentTarget<'_>) -> String {
    match target {
        AssignmentTarget::StaticMemberExpression(member)
            if expression_text(&member.object).as_deref() == Some("exports") =>
        {
            member.property.name.to_string()
        }
        _ => "module.exports".to_string(),
    }
}

fn import_status_for_path(path: &str) -> SemanticStatus {
    if path == "<dynamic>" {
        SemanticStatus::Dynamic
    } else if path.starts_with('.') || path.starts_with('/') || path.starts_with('#') {
        SemanticStatus::Unresolved
    } else {
        SemanticStatus::External
    }
}

fn module_export_source_name(path: &str) -> String {
    format!("* from {path}")
}

fn callee_text(expression: &Expression<'_>) -> Option<String> {
    expression_text(expression)
}

fn expression_text(expression: &Expression<'_>) -> Option<String> {
    match expression {
        Expression::Identifier(identifier) => Some(identifier.name.to_string()),
        Expression::StaticMemberExpression(member) => expression_text(&member.object)
            .map(|object| format!("{object}.{}", member.property.name)),
        Expression::ParenthesizedExpression(expression) => expression_text(&expression.expression),
        Expression::TSAsExpression(expression) => expression_text(&expression.expression),
        Expression::TSSatisfiesExpression(expression) => expression_text(&expression.expression),
        Expression::TSNonNullExpression(expression) => expression_text(&expression.expression),
        Expression::TSTypeAssertion(expression) => expression_text(&expression.expression),
        _ => None,
    }
}

fn scope_stable_key(
    interner: &crate::internal_core::StableKeyInterner,
    file: &SourceFile,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    scope_id: oxc_semantic::ScopeId,
) -> StableKeyId {
    let kind = scope_kind_for_ast(nodes.kind(scoping.get_node_id(scope_id)));
    ScopeFact::stable_key_for(
        interner,
        file.language,
        &scope_path_for_scope(file, scoping, nodes, scope_id),
        Some(file.relative_path.clone()),
        None,
        None,
        (kind, SemanticStatus::Resolved),
    )
}

fn add_ts_semantic_resolution_rows(
    interner: &crate::internal_core::StableKeyInterner,
    builder: &mut SemanticIndexBuilder,
    file: &SourceFile,
    source: &str,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
) {
    let parameter_symbols = collect_parameter_symbols(nodes);
    let mut resolved = scoping
        .symbol_ids()
        .flat_map(|symbol| {
            scoping
                .get_resolved_reference_ids(symbol)
                .iter()
                .map(move |reference| (symbol, *reference))
        })
        .collect::<Vec<_>>();
    resolved.sort_by(|left, right| compare_references(scoping, nodes, left.1, right.1));

    let mut targets = BTreeMap::new();
    for (symbol, reference_id) in resolved {
        let reference = scoping.get_reference(reference_id);
        let target = targets.entry(symbol).or_insert_with(|| {
            ts_symbol_stable_key(file, source, scoping, nodes, symbol, &parameter_symbols)
        });
        let span = span_from_oxc(file, nodes.kind(reference.node_id()).span());
        add_resolution_row(
            interner,
            builder,
            file,
            StableReferenceKey::encode(
                Some(target),
                file.language,
                &file.relative_path,
                scoping.symbol_name(symbol),
                &span,
            ),
            vec![target.clone()],
            ResolutionStepKind::LexicalLookup,
            SemanticStatus::Resolved,
        );
    }

    let mut unresolved = scoping
        .root_unresolved_references_ids()
        .flat_map(|references| references.collect::<Vec<_>>())
        .collect::<Vec<_>>();
    unresolved.sort_by(|left, right| compare_references(scoping, nodes, *left, *right));
    unresolved.dedup();

    for reference_id in unresolved {
        let reference = scoping.get_reference(reference_id);
        let name = reference_name(nodes, reference);
        add_resolution_row(
            interner,
            builder,
            file,
            StableReferenceKey::encode(
                None,
                file.language,
                &file.relative_path,
                &name,
                &span_from_oxc(file, nodes.kind(reference.node_id()).span()),
            ),
            Vec::new(),
            ResolutionStepKind::UnknownFallback,
            SemanticStatus::Unresolved,
        );
    }
}

/// Enclosing scopes a scope path or an owner chain names. A path names the
/// innermost of them and stands one segment for the rest, so the identities
/// of a file grow linearly with its nesting depth. Each segment carries its
/// scope's span, so a shortened path still names one scope.
const MAX_NAMED_ENCLOSING_SCOPES: usize = 64;

/// The segment that stands for the enclosing scopes a path does not name.
const OMITTED_ENCLOSING_SCOPES: &str = "...";

/// Orders scope segments given innermost first from the outermost one named,
/// naming at most [`MAX_NAMED_ENCLOSING_SCOPES`] of them.
fn bounded_outermost_first(innermost_first: impl Iterator<Item = String>) -> Vec<String> {
    let mut segments = innermost_first
        .take(MAX_NAMED_ENCLOSING_SCOPES + 1)
        .collect::<Vec<_>>();
    if segments.len() > MAX_NAMED_ENCLOSING_SCOPES {
        segments.truncate(MAX_NAMED_ENCLOSING_SCOPES);
        segments.push(OMITTED_ENCLOSING_SCOPES.to_string());
    }
    segments.reverse();
    segments
}

fn scope_path_for_scope(
    file: &SourceFile,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    scope_id: oxc_semantic::ScopeId,
) -> Vec<String> {
    let mut path = vec![file.relative_path.clone()];
    path.extend(bounded_outermost_first(
        scoping
            .scope_ancestors(scope_id)
            .map(|scope| scope_path_segment(nodes.kind(scoping.get_node_id(scope)))),
    ));
    path
}

/// The nearest enclosing node that opens a semantic scope, for every node,
/// indexed by node id. A node is created after its parent, so one pass in id
/// order finds each from its parent's.
fn semantic_scope_parents(nodes: &AstNodes<'_>) -> Vec<Option<oxc_semantic::NodeId>> {
    let mut parents: Vec<Option<oxc_semantic::NodeId>> = Vec::with_capacity(nodes.len());
    for (node_id, _) in nodes.iter_enumerated() {
        let parent = nodes.parent_id(node_id);
        let nearest = (parent.index() < node_id.index())
            .then(|| {
                if semantic_scope_kind_for_ast(nodes.kind(parent)).is_some() {
                    Some(parent)
                } else {
                    parents.get(parent.index()).copied().flatten()
                }
            })
            .flatten();
        parents.push(nearest);
    }
    parents
}

/// The enclosing semantic scope nodes of `node_id`, innermost first.
fn semantic_scope_ancestors<'n>(
    semantic_parents: &'n [Option<oxc_semantic::NodeId>],
    node_id: oxc_semantic::NodeId,
) -> impl Iterator<Item = oxc_semantic::NodeId> + 'n {
    std::iter::successors(
        semantic_parents.get(node_id.index()).copied().flatten(),
        |ancestor| semantic_parents.get(ancestor.index()).copied().flatten(),
    )
}

fn scope_path_for_node(
    file: &SourceFile,
    nodes: &AstNodes<'_>,
    semantic_parents: &[Option<oxc_semantic::NodeId>],
    node_id: oxc_semantic::NodeId,
) -> Vec<String> {
    let mut path = vec![file.relative_path.clone()];
    path.extend(bounded_outermost_first(
        std::iter::once(node_id)
            .chain(semantic_scope_ancestors(semantic_parents, node_id))
            .map(|scope| scope_path_segment(nodes.kind(scope))),
    ));
    path
}

fn nearest_semantic_scope_parent(
    interner: &crate::internal_core::StableKeyInterner,
    file: &SourceFile,
    nodes: &AstNodes<'_>,
    semantic_parents: &[Option<oxc_semantic::NodeId>],
    node_id: oxc_semantic::NodeId,
    ids_by_stable_key: &BTreeMap<StableKeyId, ScopeId>,
) -> Option<ScopeId> {
    semantic_scope_ancestors(semantic_parents, node_id).find_map(|ancestor| {
        let kind = semantic_scope_kind_for_ast(nodes.kind(ancestor))?;
        let scope_path = scope_path_for_node(file, nodes, semantic_parents, ancestor);
        let stable_key = ScopeFact::stable_key_for(
            interner,
            file.language,
            &scope_path,
            Some(file.relative_path.clone()),
            None,
            None,
            (kind, SemanticStatus::Resolved),
        );
        ids_by_stable_key.get(&stable_key).copied()
    })
}

fn semantic_scope_kind_for_ast(kind: AstKind<'_>) -> Option<ScopeKind> {
    match kind {
        AstKind::Program(_) => Some(ScopeKind::Module),
        AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => Some(ScopeKind::Function),
        AstKind::Class(_) => Some(ScopeKind::Class),
        AstKind::BlockStatement(_) => Some(ScopeKind::Block),
        AstKind::CatchClause(_) => Some(ScopeKind::Catch),
        AstKind::ForStatement(_) | AstKind::ForInStatement(_) | AstKind::ForOfStatement(_) => {
            Some(ScopeKind::Loop)
        }
        AstKind::SwitchStatement(_) => Some(ScopeKind::Switch),
        AstKind::TSInterfaceDeclaration(_)
        | AstKind::TSTypeAliasDeclaration(_)
        | AstKind::TSEnumDeclaration(_) => Some(ScopeKind::Type),
        AstKind::TSModuleDeclaration(_) => Some(ScopeKind::Namespace),
        _ => None,
    }
}

fn scope_kind_for_ast(kind: AstKind<'_>) -> ScopeKind {
    semantic_scope_kind_for_ast(kind).unwrap_or(ScopeKind::Block)
}

fn scope_path_segment(kind: AstKind<'_>) -> String {
    let span = kind.span();
    format!("{}@{}-{}", ast_kind_label(kind), span.start, span.end)
}

fn collect_ts_references(
    file: &SourceFile,
    source: &str,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    symbol_indices: &BTreeMap<OxcSymbolId, usize>,
) -> (Vec<(usize, ReferenceDraft)>, Vec<ReferenceDraft>) {
    let mut resolved = symbol_indices
        .iter()
        .flat_map(|(oxc_symbol, target)| {
            scoping
                .get_resolved_reference_ids(*oxc_symbol)
                .iter()
                .map(|reference| (*reference, *target))
        })
        .collect::<Vec<_>>();
    resolved.sort_by(|left, right| compare_references(scoping, nodes, left.0, right.0));

    let resolved_drafts = resolved
        .into_iter()
        .map(|(reference_id, target)| {
            let reference = scoping.get_reference(reference_id);
            let draft = reference_draft(
                file,
                source,
                nodes,
                reference,
                reference_name(nodes, reference),
                SymbolPrecision::ExactLocal,
            );
            (target, draft)
        })
        .collect::<Vec<_>>();

    let mut unresolved = scoping
        .root_unresolved_references_ids()
        .flat_map(|references| references.collect::<Vec<_>>())
        .collect::<Vec<_>>();
    unresolved.sort_by(|left, right| compare_references(scoping, nodes, *left, *right));
    unresolved.dedup();

    let unresolved_drafts = unresolved
        .into_iter()
        .map(|reference_id| {
            let reference = scoping.get_reference(reference_id);
            reference_draft(
                file,
                source,
                nodes,
                reference,
                reference_name(nodes, reference),
                SymbolPrecision::Unresolved,
            )
        })
        .collect::<Vec<_>>();

    (resolved_drafts, unresolved_drafts)
}

fn add_import_alias_references(
    builder: &mut SymbolGraphBuilder,
    db: &dyn FactDatabase,
    resolved_imports: &[ResolvedImportFact],
    module_nodes: &[ModuleNode],
    summaries: &[TsFileSymbolSummary],
) {
    let imports_by_key = db
        .imports()
        .iter()
        .map(|import| {
            (
                (import.file, import.path.clone(), import.span.start_byte),
                import,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let resolved_by_import = resolved_imports
        .iter()
        .map(|resolved| (resolved.import, resolved))
        .collect::<BTreeMap<_, _>>();
    let file_by_node = module_nodes
        .iter()
        .filter_map(|node| node.file.map(|file| (node.id, file)))
        .collect::<BTreeMap<ModuleNodeId, FileId>>();
    let modules = ModuleExports {
        summaries: summaries
            .iter()
            .map(|summary| (summary.file, summary))
            .collect(),
        imports_by_key: &imports_by_key,
        resolved_by_import: &resolved_by_import,
        file_by_node: &file_by_node,
    };

    for (summary, index, alias) in summaries.iter().flat_map(|summary| {
        summary
            .import_aliases
            .iter()
            .enumerate()
            .map(move |(index, alias)| (summary, index, alias))
    }) {
        let key = (
            alias.file,
            alias.import_path.clone(),
            alias.import_source_span.start_byte,
        );
        let Some(import) = imports_by_key.get(&key) else {
            let draft = import_alias_reference_draft(alias, SymbolPrecision::SetupMissing);
            builder.add_setup_missing_reference_draft(draft);
            continue;
        };
        let Some(resolved) = resolved_by_import.get(&import.id) else {
            let draft = import_alias_reference_draft(alias, SymbolPrecision::SetupMissing);
            builder.add_setup_missing_reference_draft(draft);
            continue;
        };

        add_import_alias_reference(builder, alias, resolved, &modules);
        if alias.target == ImportAliasTarget::Namespace {
            add_namespace_member_call_references(builder, summary, index, resolved, &modules);
        }
    }
}

/// Links each `ns.name(...)` call to the one declaration `name` is exported
/// as. A member the module exports ambiguously or not at all gets no
/// reference, so the call keeps no target.
fn add_namespace_member_call_references(
    builder: &mut SymbolGraphBuilder,
    summary: &TsFileSymbolSummary,
    alias_index: usize,
    resolved: &ResolvedImportFact,
    modules: &ModuleExports<'_>,
) {
    if resolved.status != ResolutionStatus::Resolved {
        return;
    }
    let Some(target_file) = resolved
        .target_node
        .and_then(|target_node| modules.file_by_node.get(&target_node).copied())
    else {
        return;
    };
    let alias = &summary.import_aliases[alias_index];
    for call in summary
        .namespace_member_calls
        .iter()
        .filter(|call| call.alias == alias_index)
    {
        let [target] = modules.exported(target_file, &call.property)[..] else {
            continue;
        };
        builder.add_reference(
            target,
            ReferenceDraft {
                language: alias.language,
                name: call.property.clone(),
                qualified_name: format!(
                    "{}::{}.{}",
                    alias.file_key, alias.local_name, call.property
                ),
                kind: ReferenceKind::Call,
                namespace: SymbolNamespace::Value,
                file: Some(alias.file),
                package: None,
                module: None,
                owner: None,
                file_key: alias.file_key.clone(),
                primary_span: Some(call.property_span.clone()),
                precision: SymbolPrecision::ModuleLinked,
            },
        );
    }
}

/// Export lookup across the module graph: local exports, then `export ... from`
/// forwarding, resolved only through imports the module graph resolved to a
/// file.
struct ModuleExports<'a> {
    summaries: BTreeMap<FileId, &'a TsFileSymbolSummary>,
    imports_by_key: &'a BTreeMap<(FileId, String, u32), &'a crate::analysis_api::ImportFact>,
    resolved_by_import: &'a BTreeMap<crate::internal_core::ImportId, &'a ResolvedImportFact>,
    file_by_node: &'a BTreeMap<ModuleNodeId, FileId>,
}

impl ModuleExports<'_> {
    fn re_export_target(&self, file: FileId, re_export: &ReExport) -> Option<FileId> {
        let key = (
            file,
            re_export.import_path.clone(),
            re_export.import_source_span.start_byte,
        );
        let import = self.imports_by_key.get(&key)?;
        let resolved = self.resolved_by_import.get(&import.id)?;
        if resolved.status != ResolutionStatus::Resolved {
            return None;
        }
        self.file_by_node.get(&resolved.target_node?).copied()
    }

    /// Declaring symbols that `name` exported from `file` binds to. An empty
    /// result means the binding could not be proven; several results mean the
    /// name is ambiguous.
    fn exported(&self, file: FileId, name: &str) -> Vec<PolintSymbolId> {
        let mut search = ReExportSearch {
            path: Vec::new(),
            lookups: 0,
        };
        let mut candidates = self
            .exported_within(file, name, &mut search)
            .unwrap_or_default();
        candidates.sort_unstable();
        candidates.dedup();
        candidates
    }

    /// `None` when the search could not finish, so no candidate set from it
    /// may be trusted.
    fn exported_within(
        &self,
        file: FileId,
        name: &str,
        search: &mut ReExportSearch,
    ) -> Option<Vec<PolintSymbolId>> {
        search.lookups += 1;
        if search.path.len() > MAX_RE_EXPORT_HOPS || search.lookups > MAX_RE_EXPORT_LOOKUPS {
            return None;
        }
        if search
            .path
            .iter()
            .any(|(seen_file, seen_name)| *seen_file == file && seen_name == name)
        {
            // A star cycle contributes no binding; a named cycle never
            // resolves, and the caller treats an empty named result as unknown.
            return Some(Vec::new());
        }
        let summary = self.summaries.get(&file)?;
        if let Some(local) = summary.exports.get(name).filter(|local| !local.is_empty()) {
            return Some(local.clone());
        }

        search.path.push((file, name.to_string()));
        let result = self.forwarded_export(summary, name, search);
        search.path.pop();
        result
    }

    fn forwarded_export(
        &self,
        summary: &TsFileSymbolSummary,
        name: &str,
        search: &mut ReExportSearch,
    ) -> Option<Vec<PolintSymbolId>> {
        let mut forwarded = false;
        let mut candidates = Vec::new();
        for re_export in &summary.re_exports {
            match &re_export.kind {
                ReExportKind::Named { exported, imported } if exported == name => {
                    forwarded = true;
                    let target = self.re_export_target(summary.file, re_export)?;
                    let found = self.exported_within(target, imported, search)?;
                    if found.is_empty() {
                        return None;
                    }
                    candidates.extend(found);
                }
                ReExportKind::StarAs { exported } if exported == name => return None,
                _ => {}
            }
        }
        if forwarded || name == "default" {
            return Some(candidates);
        }

        for re_export in &summary.re_exports {
            if re_export.kind != ReExportKind::Star {
                continue;
            }
            // An unresolved star source cannot supply a second binding to a
            // name that resolves elsewhere: duplicate star bindings make the
            // name ambiguous, and importing an ambiguous name is an error.
            if let Some(target) = self.re_export_target(summary.file, re_export) {
                candidates.extend(self.exported_within(target, name, search)?);
            }
        }
        Some(candidates)
    }
}

struct ReExportSearch {
    path: Vec<(FileId, String)>,
    lookups: usize,
}

fn add_import_alias_reference(
    builder: &mut SymbolGraphBuilder,
    alias: &ImportAlias,
    resolved: &ResolvedImportFact,
    modules: &ModuleExports<'_>,
) {
    match resolved.status {
        ResolutionStatus::Resolved => {
            let Some(target_file) = resolved
                .target_node
                .and_then(|target_node| modules.file_by_node.get(&target_node).copied())
            else {
                let draft = import_alias_reference_draft(alias, SymbolPrecision::Unresolved);
                builder.add_unresolved_reference(draft);
                return;
            };
            let candidates = import_alias_candidates(alias, target_file, modules);
            match candidates.as_slice() {
                [target] => {
                    let draft = import_alias_reference_draft(alias, SymbolPrecision::ModuleLinked);
                    builder.add_reference(*target, draft);
                }
                [] => {
                    let draft = import_alias_reference_draft(alias, SymbolPrecision::Unresolved);
                    builder.add_unresolved_reference(draft);
                }
                _ => {
                    let draft = import_alias_reference_draft(alias, SymbolPrecision::Ambiguous);
                    builder.add_ambiguous_reference(candidates, draft);
                }
            }
        }
        ResolutionStatus::SetupMissing => {
            let draft = import_alias_reference_draft(alias, SymbolPrecision::SetupMissing);
            builder.add_setup_missing_reference_draft(draft);
        }
        ResolutionStatus::Unsupported => {
            let draft = import_alias_reference_draft(alias, SymbolPrecision::Unsupported);
            builder.add_unsupported_reference_draft(draft);
        }
        ResolutionStatus::External | ResolutionStatus::Unresolved | ResolutionStatus::Dynamic => {
            let draft = import_alias_reference_draft(alias, SymbolPrecision::Unresolved);
            builder.add_unresolved_reference(draft);
        }
        _ => {
            let draft = import_alias_reference_draft(alias, SymbolPrecision::Unresolved);
            builder.add_unresolved_reference(draft);
        }
    }
}

fn import_alias_candidates(
    alias: &ImportAlias,
    target_file: FileId,
    modules: &ModuleExports<'_>,
) -> Vec<PolintSymbolId> {
    match &alias.target {
        ImportAliasTarget::Named(name) => modules.exported(target_file, name),
        ImportAliasTarget::Default => modules.exported(target_file, "default"),
        ImportAliasTarget::Namespace => {
            let Some(summary) = modules.summaries.get(&target_file) else {
                return Vec::new();
            };
            let mut candidates = summary
                .exports
                .values()
                .flat_map(|symbols| symbols.iter().copied())
                .collect::<Vec<_>>();
            candidates.sort_unstable();
            candidates.dedup();
            candidates
        }
    }
}

fn import_alias_reference_draft(alias: &ImportAlias, precision: SymbolPrecision) -> ReferenceDraft {
    ReferenceDraft {
        language: alias.language,
        name: alias.local_name.clone(),
        qualified_name: format!("{}::{}", alias.file_key, alias.local_name),
        kind: ReferenceKind::Import,
        namespace: alias.namespace,
        file: Some(alias.file),
        package: None,
        module: None,
        owner: None,
        file_key: alias.file_key.clone(),
        primary_span: Some(alias.local_span.clone()),
        precision,
    }
}

fn compare_references(
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    left: OxcReferenceId,
    right: OxcReferenceId,
) -> std::cmp::Ordering {
    let left = scoping.get_reference(left);
    let right = scoping.get_reference(right);
    let key = |reference: &Reference| {
        let span = nodes.kind(reference.node_id()).span();
        (span.start, span.end)
    };
    key(left)
        .cmp(&key(right))
        .then_with(|| reference_name(nodes, left).cmp(&reference_name(nodes, right)))
}

fn reference_draft(
    file: &SourceFile,
    _source: &str,
    nodes: &AstNodes<'_>,
    reference: &Reference,
    name: String,
    precision: SymbolPrecision,
) -> ReferenceDraft {
    let flags = reference.flags();
    ReferenceDraft {
        language: file.language,
        name: name.clone(),
        qualified_name: format!("{}::{name}", file.relative_path),
        kind: reference_kind(flags, nodes, reference),
        namespace: reference_namespace(flags),
        file: Some(file.id),
        package: None,
        module: None,
        owner: None,
        file_key: file.relative_path.clone(),
        primary_span: Some(span_from_oxc(file, nodes.kind(reference.node_id()).span())),
        precision,
    }
}

fn reference_name(nodes: &AstNodes<'_>, reference: &Reference) -> String {
    match nodes.kind(reference.node_id()) {
        AstKind::IdentifierReference(identifier) => identifier.name.to_string(),
        AstKind::BindingIdentifier(identifier) => identifier.name.to_string(),
        AstKind::IdentifierName(identifier) => identifier.name.to_string(),
        kind => {
            let span = kind.span();
            format!("<reference:{}-{}>", span.start, span.end)
        }
    }
}

fn reference_kind(
    flags: ReferenceFlags,
    nodes: &AstNodes<'_>,
    reference: &Reference,
) -> ReferenceKind {
    if flags.is_type() || flags.is_value_as_type() {
        ReferenceKind::TypeUse
    } else if is_call_reference(nodes, reference.node_id()) {
        ReferenceKind::Call
    } else if flags.is_read_write() {
        ReferenceKind::ReadWrite
    } else if flags.is_write() {
        ReferenceKind::Write
    } else if flags.is_read() {
        ReferenceKind::Read
    } else {
        ReferenceKind::Unknown
    }
}

fn is_call_reference(nodes: &AstNodes<'_>, node_id: oxc_semantic::NodeId) -> bool {
    matches!(
        nodes.parent_kind(node_id),
        AstKind::CallExpression(_) | AstKind::NewExpression(_)
    )
}

fn reference_namespace(flags: ReferenceFlags) -> SymbolNamespace {
    if flags.is_namespace() {
        SymbolNamespace::Namespace
    } else if flags.is_type() || flags.is_value_as_type() {
        SymbolNamespace::Type
    } else if flags.is_value() {
        SymbolNamespace::Value
    } else {
        SymbolNamespace::Unknown
    }
}

fn collect_symbol_definitions(
    file: &SourceFile,
    scoping: &Scoping,
    oxc_symbol: OxcSymbolId,
    name: String,
    qualified_name: String,
    namespace: SymbolNamespace,
    is_exported: bool,
) -> Vec<DefinitionDraft> {
    let redeclarations = scoping.symbol_redeclarations(oxc_symbol);
    if redeclarations.is_empty() {
        let flags = scoping.symbol_flags(oxc_symbol);
        let span = span_from_oxc(file, scoping.symbol_span(oxc_symbol));
        return vec![definition_draft(
            file,
            name,
            qualified_name,
            namespace,
            flags,
            Some(span),
            true,
            is_exported,
        )];
    }

    redeclarations
        .iter()
        .enumerate()
        .map(|(index, redeclaration)| {
            definition_draft(
                file,
                name.clone(),
                qualified_name.clone(),
                namespace,
                redeclaration.flags,
                Some(span_from_oxc(file, redeclaration.span)),
                index == 0,
                is_exported,
            )
        })
        .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "definition drafts mirror the public fact identity and span fields"
)]
fn definition_draft(
    file: &SourceFile,
    name: String,
    qualified_name: String,
    namespace: SymbolNamespace,
    flags: SymbolFlags,
    primary_span: Option<Span>,
    is_primary: bool,
    is_exported: bool,
) -> DefinitionDraft {
    DefinitionDraft {
        language: file.language,
        name,
        qualified_name,
        kind: definition_kind(flags, is_exported),
        namespace,
        file: Some(file.id),
        package: None,
        module: None,
        owner: None,
        file_key: file.relative_path.clone(),
        primary_span,
        is_primary,
        is_exported,
        precision: SymbolPrecision::ExactLocal,
    }
}

fn definition_kind(flags: SymbolFlags, is_exported: bool) -> DefinitionKind {
    if flags.is_import() {
        DefinitionKind::Import
    } else if is_exported {
        DefinitionKind::Export
    } else {
        DefinitionKind::Declaration
    }
}

fn symbol_kind(flags: SymbolFlags, is_parameter: bool) -> SymbolKind {
    if flags.is_import() {
        SymbolKind::Import
    } else if is_parameter {
        SymbolKind::Parameter
    } else if flags.is_interface() {
        SymbolKind::Interface
    } else if flags.is_type_alias() {
        SymbolKind::TypeAlias
    } else if flags.is_enum_member() {
        SymbolKind::EnumMember
    } else if flags.is_enum() {
        SymbolKind::Enum
    } else if flags.is_class() {
        SymbolKind::Class
    } else if flags.is_function() {
        SymbolKind::Function
    } else if flags.is_const_variable() {
        SymbolKind::Constant
    } else if flags.is_namespace_module() || flags.is_value_module() {
        SymbolKind::Namespace
    } else if flags.is_variable() {
        SymbolKind::Variable
    } else {
        SymbolKind::Unknown
    }
}

fn symbol_namespace(flags: SymbolFlags) -> SymbolNamespace {
    if flags.is_namespace_module() || flags.is_value_module() {
        SymbolNamespace::Namespace
    } else if flags.is_type() && !flags.is_value() {
        SymbolNamespace::Type
    } else if flags.is_value() {
        SymbolNamespace::Value
    } else if flags.is_type() {
        SymbolNamespace::Type
    } else {
        SymbolNamespace::Unknown
    }
}

fn collect_parameter_symbols(nodes: &AstNodes<'_>) -> BTreeSet<OxcSymbolId> {
    nodes
        .iter_enumerated()
        .filter_map(|(node_id, node)| {
            let AstKind::BindingIdentifier(identifier) = node.kind() else {
                return None;
            };
            let is_parameter = nodes.ancestor_kinds(node_id).any(|kind| {
                matches!(
                    kind,
                    AstKind::FormalParameter(_)
                        | AstKind::FormalParameterRest(_)
                        | AstKind::CatchParameter(_)
                        | AstKind::TSThisParameter(_)
                )
            });
            is_parameter.then(|| identifier.symbol_id.get()).flatten()
        })
        .collect()
}

fn owner_chain(
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    scope_id: oxc_semantic::ScopeId,
) -> Vec<String> {
    bounded_outermost_first(scoping.scope_ancestors(scope_id).filter_map(|scope| {
        let node_id = scoping.get_node_id(scope);
        let kind = nodes.kind(node_id);
        if matches!(kind, AstKind::Program(_)) {
            return None;
        }
        let span = kind.span();
        Some(format!(
            "{}@{}-{}",
            ast_kind_label(kind),
            span.start,
            span.end
        ))
    }))
}

fn ast_kind_label(kind: AstKind<'_>) -> &'static str {
    match kind {
        AstKind::Function(_) => "function",
        AstKind::ArrowFunctionExpression(_) => "arrow",
        AstKind::Class(_) => "class",
        AstKind::BlockStatement(_) => "block",
        AstKind::CatchClause(_) => "catch",
        AstKind::ForStatement(_) => "for",
        AstKind::ForInStatement(_) => "for-in",
        AstKind::ForOfStatement(_) => "for-of",
        AstKind::SwitchStatement(_) => "switch",
        AstKind::TSInterfaceDeclaration(_) => "interface",
        AstKind::TSTypeAliasDeclaration(_) => "type",
        AstKind::TSEnumDeclaration(_) => "enum",
        _ => "scope",
    }
}

fn qualified_name(file_key: &str, owner_chain: &[String], name: &str) -> String {
    if owner_chain.is_empty() {
        format!("{file_key}::{name}")
    } else {
        format!("{file_key}::{}::{name}", owner_chain.join("::"))
    }
}

fn collect_import_aliases(
    file: &SourceFile,
    _source: &str,
    program: &Program<'_>,
) -> Vec<ImportAlias> {
    let mut aliases = Vec::new();

    for statement in &program.body {
        let Statement::ImportDeclaration(import) = statement else {
            continue;
        };
        let Some(specifiers) = &import.specifiers else {
            continue;
        };
        let import_path = import.source.value.to_string();
        let import_source_span = span_from_oxc(file, import.source.span);

        for specifier in specifiers {
            match specifier {
                // default import alias
                ImportDeclarationSpecifier::ImportDefaultSpecifier(default) => {
                    aliases.push(ImportAlias {
                        file: file.id,
                        language: file.language,
                        file_key: file.relative_path.clone(),
                        import_path: import_path.clone(),
                        import_source_span: import_source_span.clone(),
                        local_name: default.local.name.to_string(),
                        local_span: span_from_oxc(file, default.local.span),
                        target: ImportAliasTarget::Default,
                        namespace: SymbolNamespace::Value,
                    });
                }
                // namespace import alias
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(namespace) => {
                    aliases.push(ImportAlias {
                        file: file.id,
                        language: file.language,
                        file_key: file.relative_path.clone(),
                        import_path: import_path.clone(),
                        import_source_span: import_source_span.clone(),
                        local_name: namespace.local.name.to_string(),
                        local_span: span_from_oxc(file, namespace.local.span),
                        target: ImportAliasTarget::Namespace,
                        namespace: SymbolNamespace::Namespace,
                    });
                }
                ImportDeclarationSpecifier::ImportSpecifier(named) => {
                    let is_type_import = matches!(import.import_kind, ImportOrExportKind::Type)
                        || matches!(named.import_kind, ImportOrExportKind::Type);
                    aliases.push(ImportAlias {
                        file: file.id,
                        language: file.language,
                        file_key: file.relative_path.clone(),
                        import_path: import_path.clone(),
                        import_source_span: import_source_span.clone(),
                        local_name: named.local.name.to_string(),
                        local_span: span_from_oxc(file, named.local.span),
                        target: ImportAliasTarget::Named(module_export_name_text(&named.imported)),
                        namespace: if is_type_import {
                            SymbolNamespace::Type
                        } else {
                            SymbolNamespace::Value
                        },
                    });
                }
            }
        }
    }

    aliases
}

/// Calls whose callee is exactly `ns.name`, with `ns` bound to one of the
/// file's namespace imports (a shadowing local of the same name is not).
fn collect_namespace_member_calls(
    file: &SourceFile,
    source: &str,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
    import_aliases: &[ImportAlias],
) -> Vec<NamespaceMemberCall> {
    let namespace_by_binding = import_aliases
        .iter()
        .enumerate()
        .filter(|(_, alias)| alias.target == ImportAliasTarget::Namespace)
        .map(|(index, alias)| {
            (
                (alias.local_span.start_byte, alias.local_span.end_byte),
                index,
            )
        })
        .collect::<BTreeMap<_, _>>();
    if namespace_by_binding.is_empty() {
        return Vec::new();
    }

    let mut calls = Vec::new();
    for node in nodes.iter() {
        let AstKind::CallExpression(call) = node.kind() else {
            continue;
        };
        let Expression::StaticMemberExpression(member) = &call.callee else {
            continue;
        };
        let Expression::Identifier(object) = &member.object else {
            continue;
        };
        let Some(binding) = object
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id())
        else {
            continue;
        };
        let binding_span = scoping.symbol_span(binding);
        let Some(alias) = namespace_by_binding.get(&(binding_span.start, binding_span.end)) else {
            continue;
        };
        calls.push(NamespaceMemberCall {
            alias: *alias,
            property: member.property.name.to_string(),
            property_span: span_from_oxc(file, member.property.span),
            call_span: span_from_oxc(
                file,
                crate::ts::spans::normalized_call_expression_span(source, call),
            ),
        });
    }
    calls.sort_by_key(|call| (call.property_span.start_byte, call.property_span.end_byte));
    calls
}

fn collect_re_exports(file: &SourceFile, program: &Program<'_>) -> Vec<ReExport> {
    let mut re_exports = Vec::new();
    for statement in &program.body {
        match statement {
            Statement::ExportNamedDeclaration(export) => {
                let Some(module_source) = &export.source else {
                    continue;
                };
                for specifier in &export.specifiers {
                    re_exports.push(ReExport {
                        import_path: module_source.value.to_string(),
                        import_source_span: span_from_oxc(file, module_source.span),
                        kind: ReExportKind::Named {
                            exported: module_export_name_text(&specifier.exported),
                            imported: module_export_name_text(&specifier.local),
                        },
                    });
                }
            }
            Statement::ExportAllDeclaration(export) => {
                re_exports.push(ReExport {
                    import_path: export.source.value.to_string(),
                    import_source_span: span_from_oxc(file, export.source.span),
                    kind: match &export.exported {
                        Some(exported) => ReExportKind::StarAs {
                            exported: module_export_name_text(exported),
                        },
                        None => ReExportKind::Star,
                    },
                });
            }
            _ => {}
        }
    }
    re_exports
}

fn collect_export_names(
    program: &Program<'_>,
    scoping: &Scoping,
) -> BTreeMap<OxcSymbolId, BTreeSet<String>> {
    let mut exports = BTreeMap::<OxcSymbolId, BTreeSet<String>>::new();

    for statement in &program.body {
        match statement {
            Statement::ExportNamedDeclaration(export) => {
                if let Some(declaration) = &export.declaration {
                    let mut declarations = Vec::new();
                    collect_declaration_symbols(declaration, &mut declarations);
                    for (symbol, name) in declarations {
                        exports.entry(symbol).or_default().insert(name);
                    }
                }

                if export.source.is_none() {
                    for specifier in &export.specifiers {
                        if let Some(symbol) = module_export_name_symbol(&specifier.local, scoping) {
                            exports
                                .entry(symbol)
                                .or_default()
                                .insert(module_export_name_text(&specifier.exported));
                        }
                    }
                }
            }
            Statement::ExportDefaultDeclaration(export) => {
                if let Some(symbol) = default_export_symbol(&export.declaration, scoping) {
                    exports
                        .entry(symbol)
                        .or_default()
                        .insert("default".to_string());
                }
            }
            _ => {}
        }
    }

    exports
}

fn collect_declaration_symbols(
    declaration: &Declaration<'_>,
    symbols: &mut Vec<(OxcSymbolId, String)>,
) {
    match declaration {
        Declaration::VariableDeclaration(declaration) => {
            for declarator in &declaration.declarations {
                collect_binding_pattern_symbols(&declarator.id, symbols);
            }
        }
        Declaration::FunctionDeclaration(function) => {
            if let Some(id) = &function.id {
                collect_binding_identifier_symbol(id, symbols);
            }
        }
        Declaration::ClassDeclaration(class) => {
            if let Some(id) = &class.id {
                collect_binding_identifier_symbol(id, symbols);
            }
        }
        Declaration::TSTypeAliasDeclaration(type_alias) => {
            collect_binding_identifier_symbol(&type_alias.id, symbols);
        }
        Declaration::TSInterfaceDeclaration(interface) => {
            collect_binding_identifier_symbol(&interface.id, symbols);
        }
        Declaration::TSEnumDeclaration(enumeration) => {
            collect_binding_identifier_symbol(&enumeration.id, symbols);
        }
        Declaration::TSModuleDeclaration(_)
        | Declaration::TSGlobalDeclaration(_)
        | Declaration::TSImportEqualsDeclaration(_) => {}
    }
}

fn collect_binding_pattern_symbols(
    pattern: &BindingPattern<'_>,
    symbols: &mut Vec<(OxcSymbolId, String)>,
) {
    match pattern {
        BindingPattern::BindingIdentifier(identifier) => {
            collect_binding_identifier_symbol(identifier, symbols);
        }
        BindingPattern::ObjectPattern(pattern) => {
            for property in &pattern.properties {
                collect_binding_pattern_symbols(&property.value, symbols);
            }
            if let Some(rest) = &pattern.rest {
                collect_binding_pattern_symbols(&rest.argument, symbols);
            }
        }
        BindingPattern::ArrayPattern(pattern) => {
            for element in pattern.elements.iter().flatten() {
                collect_binding_pattern_symbols(element, symbols);
            }
            if let Some(rest) = &pattern.rest {
                collect_binding_pattern_symbols(&rest.argument, symbols);
            }
        }
        BindingPattern::AssignmentPattern(pattern) => {
            collect_binding_pattern_symbols(&pattern.left, symbols);
        }
    }
}

fn collect_binding_identifier_symbol(
    identifier: &BindingIdentifier<'_>,
    symbols: &mut Vec<(OxcSymbolId, String)>,
) {
    if let Some(symbol) = identifier.symbol_id.get() {
        symbols.push((symbol, identifier.name.to_string()));
    }
}

fn default_export_symbol(
    declaration: &ExportDefaultDeclarationKind<'_>,
    scoping: &Scoping,
) -> Option<OxcSymbolId> {
    match declaration {
        ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
            function.id.as_ref()?.symbol_id.get()
        }
        ExportDefaultDeclarationKind::ClassDeclaration(class) => class.id.as_ref()?.symbol_id.get(),
        ExportDefaultDeclarationKind::TSInterfaceDeclaration(interface) => {
            interface.id.symbol_id.get()
        }
        _ => declaration
            .as_expression()
            .and_then(|expression| expression_symbol(expression, scoping)),
    }
}

fn expression_symbol(expression: &Expression<'_>, scoping: &Scoping) -> Option<OxcSymbolId> {
    match expression {
        Expression::Identifier(identifier) => identifier
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id()),
        Expression::ParenthesizedExpression(expression) => {
            expression_symbol(&expression.expression, scoping)
        }
        Expression::TSAsExpression(expression) => {
            expression_symbol(&expression.expression, scoping)
        }
        Expression::TSSatisfiesExpression(expression) => {
            expression_symbol(&expression.expression, scoping)
        }
        Expression::TSNonNullExpression(expression) => {
            expression_symbol(&expression.expression, scoping)
        }
        Expression::TSTypeAssertion(expression) => {
            expression_symbol(&expression.expression, scoping)
        }
        _ => None,
    }
}

fn module_export_name_symbol(
    name: &ModuleExportName<'_>,
    scoping: &Scoping,
) -> Option<OxcSymbolId> {
    match name {
        ModuleExportName::IdentifierReference(identifier) => identifier
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id()),
        ModuleExportName::IdentifierName(_) | ModuleExportName::StringLiteral(_) => None,
    }
}

fn module_export_name_text(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(identifier) => identifier.name.to_string(),
        ModuleExportName::IdentifierReference(identifier) => identifier.name.to_string(),
        ModuleExportName::StringLiteral(literal) => literal.value.to_string(),
    }
}

fn span_from_oxc(file: &SourceFile, span: oxc_span::Span) -> Span {
    file.span_from_byte_range(span.start as usize, span.end as usize)
}

fn oxc_diagnostics(
    file: &SourceFile,
    diagnostics: &[impl std::fmt::Display],
    rule_id: &str,
) -> Vec<Diagnostic> {
    diagnostics
        .iter()
        .map(|error| {
            Diagnostic::error(
                rule_id,
                file.relative_path.clone(),
                TextRange::point(1, 1),
                format!("TS/JS semantic provider reported an error: {error}"),
            )
        })
        .collect()
}

#[cfg(test)]
include!("symbol_graph_frontend_tests.rs");
#[cfg(test)]
include!("symbol_graph_tests.rs");
