//! Pins the encoding of every snapshot section and every RPC message to
//! `SNAPSHOT_PROTOCOL_VERSION`.
//!
//! An engine and a thin-SDK host from different polint releases agree only on
//! the protocol version. Most fact sections are positional (`PLF1`), so a field
//! that is added, removed, reordered or retyped is misread without an error.
//! Each section and each message is therefore encoded from hand-built values,
//! never from running analysis, and its hash is pinned: a changed hash is a new
//! wire format, and the version and the pins change together.
//!
//! The samples fill every `Option` and every collection, and hold every variant
//! of every enum they carry. Which variants an enum has is read from its own
//! `Deserialize` implementation, so a variant added later fails the test until
//! it is sampled and its encoding pinned. Which sections exist is read from the
//! `SEC_*` declarations, so a new section fails the test the same way.

use std::cell::Cell;
use std::collections::BTreeSet;

use serde::Serialize;
use serde::de::{self, DeserializeOwned, Visitor};

use super::SNAPSHOT_PROTOCOL_VERSION;

/// The protocol version the pins below were taken at.
const PINNED_PROTOCOL_VERSION: u32 = 5;

const WIRE_FORMAT_CHANGED: &str =
    "the snapshot wire format changed; bump SNAPSHOT_PROTOCOL_VERSION and update this pin";

/// Compares each named sample's hash with its pin. Fails naming every sample
/// whose bytes changed, every sample without a pin and every pin without a
/// sample, and prints the current pins for the update.
fn assert_pinned(domain: &[u8], samples: &[(String, Vec<u8>)], pins: &[(&str, &str)]) {
    let mut names = BTreeSet::new();
    let mut problems = Vec::new();
    let mut current = Vec::new();
    for (name, bytes) in samples {
        assert!(names.insert(name.as_str()), "sample {name} is named twice");
        let digest = crate::bin_codec::fast_hash_128_hex(domain, bytes);
        match pins.iter().find(|(pinned, _)| pinned == name) {
            Some((_, expected)) if *expected == digest => {}
            Some((_, expected)) => problems.push(format!("{name} changed: {expected} -> {digest}")),
            None => problems.push(format!("{name} has no pin")),
        }
        current.push(format!("    (\"{name}\", \"{digest}\"),"));
    }
    for (pinned, _) in pins {
        if !names.contains(pinned) {
            problems.push(format!("{pinned} is pinned but no longer sampled"));
        }
    }
    if SNAPSHOT_PROTOCOL_VERSION != PINNED_PROTOCOL_VERSION {
        problems.push(format!(
            "the pins are for protocol {PINNED_PROTOCOL_VERSION}, the code speaks {SNAPSHOT_PROTOCOL_VERSION}"
        ));
    }
    assert!(
        problems.is_empty(),
        "{WIRE_FORMAT_CHANGED}\n{}\ncurrent pins:\n{}",
        problems.join("\n"),
        current.join("\n")
    );
}

/// The variant names `T`'s derived `Deserialize` accepts: every variant the
/// wire can carry.
fn variant_names<T: DeserializeOwned>() -> BTreeSet<&'static str> {
    struct Probe<'a>(&'a Cell<&'static [&'static str]>);

    impl<'de> de::Deserializer<'de> for Probe<'_> {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("not an enum"))
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self,
            _name: &'static str,
            variants: &'static [&'static str],
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0.set(variants);
            Err(de::Error::custom("variants read"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct identifier ignored_any
        }
    }

    let variants = Cell::new(&[][..]);
    let _ = T::deserialize(Probe(&variants));
    assert!(
        !variants.get().is_empty(),
        "{} does not deserialize as an enum",
        std::any::type_name::<T>()
    );
    variants.get().iter().copied().collect()
}

/// The variant an externally tagged enum value was serialized as.
fn variant_of<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value).expect("sample serializes") {
        serde_json::Value::String(name) => name,
        serde_json::Value::Object(map) if map.len() == 1 => {
            map.into_iter().next().expect("one entry").0
        }
        other => panic!("{other} is not an externally tagged enum value"),
    }
}

/// Fails unless `samples` hold every variant of `T`.
fn assert_covers<T: Serialize + DeserializeOwned>(samples: &[T]) {
    let sampled: BTreeSet<String> = samples.iter().map(variant_of).collect();
    let missing: Vec<&str> = variant_names::<T>()
        .into_iter()
        .filter(|name| !sampled.contains(*name))
        .collect();
    assert!(
        missing.is_empty(),
        "{} variants {missing:?} are not sampled: add them so their encoding is pinned",
        std::any::type_name::<T>()
    );
}

/// `values`, after checking they are every variant of `T`.
fn every<T: Serialize + DeserializeOwned>(values: Vec<T>) -> Vec<T> {
    assert_covers(&values);
    values
}

/// The `i`th value, cycling.
fn pick<T: Clone>(values: &[T], i: usize) -> T {
    values[i % values.len()].clone()
}

/// Fails on a `null`, an empty list or an empty map anywhere in `sample`, so
/// every optional field and every collection carries a value whose encoding
/// the pin covers. Structured evidence is skipped: its schema has required
/// empty lists, and its own tests own its shape.
fn assert_filled<T: Serialize + ?Sized>(what: &str, sample: &T) {
    fn walk(path: &str, value: &serde_json::Value, empty: &mut Vec<String>) {
        match value {
            serde_json::Value::Null => empty.push(path.to_string()),
            serde_json::Value::Array(items) if items.is_empty() => empty.push(path.to_string()),
            serde_json::Value::Object(map) if map.is_empty() => empty.push(path.to_string()),
            serde_json::Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    walk(&format!("{path}[{index}]"), item, empty);
                }
            }
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    if key != "evidence_v1" && key != "structured_evidence" {
                        walk(&format!("{path}.{key}"), item, empty);
                    }
                }
            }
            _ => {}
        }
    }
    let mut empty = Vec::new();
    walk(
        what,
        &serde_json::to_value(sample).expect("sample serializes"),
        &mut empty,
    );
    assert!(
        empty.is_empty(),
        "{what} leaves {empty:?} empty: fill them so their encoding is pinned"
    );
}

/// Every snapshot section, from a database filled by hand.
#[cfg(all(unix, feature = "engine"))]
mod sections {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::{assert_filled, assert_pinned, every, pick};
    use crate::analysis_api::ImportSyntax;
    use crate::config::{PathContextPair, PathContextsConfig};
    use crate::core::go_semantic_facts::{
        GoGenericKind, GoRouteFunction, GoRouteFunctionKind, GoRouteTransport, GoSemanticFieldFact,
        GoSemanticFieldId, GoSemanticFunctionFact, GoSemanticFunctionId, GoSemanticFunctionKind,
        GoSemanticImplementsFact, GoSemanticImplementsId, GoSemanticInstantiationFact,
        GoSemanticInstantiationId, GoSemanticMethodSetFact, GoSemanticMethodSetId,
        GoSemanticParamFact, GoSemanticParamId, GoSemanticRouteFact, GoSemanticRouteId,
        GoSemanticRouteServeFact, GoSemanticRouteServeId,
    };
    use crate::core::view_index::CallGraphCorrections;
    use crate::core::{
        AnalysisDb, BranchId, BranchObligation, CapabilityCompleteness,
        CapabilityCompletenessStatus, CapabilitySupport, CapabilitySupportStatus,
        CapabilitySupportView, ChangeStatus, ChangedFile, CompletenessView, ComplexityMetricFact,
        CoverageFact, DefinitionFact, DefinitionId, DefinitionKind, FileId, FileMetricFact,
        FunctionFact, FunctionId, FunctionMetricFact, GoTypeDeclFact, GoTypeDeclKind, ImportFact,
        ImportId, JsxAttributeFact, Language, ModuleEdge, ModuleEdgeId, ModuleEdgeKind, ModuleNode,
        ModuleNodeId, ModuleNodeKind, PackageFact, PackageId, ReferenceFact, ReferenceId,
        ReferenceKind, ResolutionPrecision, ResolutionStatus, ResolvedImportFact, ResolvedImportId,
        ReviewChangeset, RuleKind, Span, StableKeyId, StableKeyInterner, StringLiteralFact,
        SymbolFact, SymbolId, SymbolKind, SymbolNamespace, SymbolPrecision, SymbolResolutionStatus,
        TestFact, TsClassFact, TsComponentFact, UnresolvedReason,
    };
    use crate::diagnostics::Severity;
    use crate::go::semantic::store::GoSemanticFactsOutput;
    use crate::path_context::PathContextIndex;
    use crate::sdk::facts::{CallEdgeAlgorithm, CallEdgePrecision};
    use crate::snapshot_protocol::{
        SEC_CALL_GRAPH, SEC_CALL_GRAPH_CORRECTIONS, SEC_IMPORTS, SEC_STABLE_KEYS, SnapshotCallEdge,
        SnapshotFactSelection, SnapshotHeader, WireRuleOptions, WireTomlValue, snapshot_layout,
        write_snapshot_to_writer,
    };

    /// The hash of each section's payload and of the header, by name.
    const SECTION_PINS: &[(&str, &str)] = &[
        ("header/Check", "ecdd9b5a7d2553d6c595f34453b9a0d4"),
        ("header/Review", "c2fb745095f71045267d605227172dab"),
        ("SEC_FILES_META", "3b2d8691fda29b1d7e603b1a1de27634"),
        ("SEC_PATH_CONTEXTS", "1a2120289cb52ed8941f2f3ca2d113bd"),
        ("SEC_CHANGESET", "cd4aa364ddd4b26f8d7084647667e379"),
        ("SEC_PACKAGES", "c7736551a6bd179b870ce89230441fa0"),
        ("SEC_FUNCTIONS", "f1a7bcb467dedf5ec9386fcd29c8ba2d"),
        ("SEC_FILE_METRICS", "0dd115115cb4c0fbbd6997fda5dfa2a8"),
        ("SEC_FUNCTION_METRICS", "e7dd4c9fa593162aa6e17b7cc55ec520"),
        ("SEC_COMPLEXITY_METRICS", "402b346bf9ed37413aa64d569d10e51d"),
        ("SEC_IMPORTS", "547c4ed511b6b93316a6855184fc8b6a"),
        ("SEC_RESOLVED_IMPORTS", "2ab21990400d6511cc8c358b2b73bd21"),
        ("SEC_MODULE_NODES", "5a5eb8c7e83b3dbb0391c92c4770ab50"),
        ("SEC_MODULE_EDGES", "64501ad40bee661223cfcff725e0c319"),
        ("SEC_STABLE_KEYS", "2e5d31f0d8365b7e2d76ae8f7fc15fb4"),
        ("SEC_SYMBOLS", "1945d098bcfc8c283dccc98121db8ccb"),
        ("SEC_DEFINITIONS", "a89c5dcb7d30ed9138de931f7f1f1074"),
        ("SEC_REFERENCES", "62e00a87ea4f75485973d42fcb13d8f3"),
        ("SEC_BRANCHES", "1f674b92720d395a0adae1f11a6cb670"),
        ("SEC_TESTS", "08f7a6e0c09448077871905037646a82"),
        ("SEC_GO_TYPES", "b921d15288e6118853c0d8d32995efc2"),
        ("SEC_TS_COMPONENTS", "c66ea0852d0f9d76ee228a9955c4a0b4"),
        ("SEC_TS_CLASSES", "e3629d79f9ae0757833140120690fc59"),
        ("SEC_STRING_LITERALS", "759b67cbda1255dd9509f658edc67f6f"),
        ("SEC_JSX_ATTRIBUTES", "d3cb572afb0eab8e8d1989fe4438eaa6"),
        ("SEC_COVERAGE", "29a34daa837088c2f9c2c5e184fd8f44"),
        ("SEC_CALL_GRAPH", "10e88f34e7b6106d42a4e2207411c7a1"),
        ("SEC_GO_SEM_FUNCTIONS", "6a7cda26fad49e1ccc640bf0daf7c593"),
        ("SEC_GO_SEM_PARAMS", "0f3f0164cc21457756758810743e6713"),
        ("SEC_GO_SEM_FIELDS", "22a2219e7a389092a1c6b18ce3000b06"),
        (
            "SEC_GO_SEM_INSTANTIATIONS",
            "3b2a076485689b65600d259e1c84fcc5",
        ),
        ("SEC_GO_SEM_METHOD_SETS", "f5f19ebee0ef62a6fc5b9f19b2dd4b06"),
        ("SEC_GO_SEM_IMPLEMENTS", "f120d403ade5d4470cb068f760405e69"),
        ("SEC_GO_SEM_ROUTES", "d1843ae68cf06b15e7591d203365135e"),
        (
            "SEC_GO_SEM_ROUTE_SERVES",
            "b2534d41f383fd7cddc4a945653a5de9",
        ),
        (
            "SEC_CALL_GRAPH_CORRECTIONS",
            "75fad2c59386c3f778e8ce8bef1310c9",
        ),
        ("SEC_SOURCE_BLOB", "bfe50ffb887ab5d0074c9a03ad750b0f"),
    ];

    /// The section ids the protocol declares, read from the `SEC_*` constants
    /// so a section added there must be sampled here.
    fn declared_sections() -> BTreeMap<u8, &'static str> {
        const SOURCE: &str = include_str!("../snapshot_protocol.rs");
        let mut declared = BTreeMap::new();
        for line in SOURCE.lines() {
            let Some(rest) = line.trim().strip_prefix("const SEC_") else {
                continue;
            };
            let (name, id) = rest
                .split_once(": u8 = ")
                .unwrap_or_else(|| panic!("unreadable section declaration `{line}`"));
            let id: u8 = id
                .trim_end_matches(';')
                .parse()
                .unwrap_or_else(|_| panic!("unreadable section id in `{line}`"));
            assert!(
                declared.insert(id, name).is_none(),
                "section id {id} is declared twice"
            );
        }
        assert_eq!(
            declared.get(&SEC_IMPORTS),
            Some(&"IMPORTS"),
            "the section declarations are read"
        );
        declared
    }

    fn languages() -> Vec<Language> {
        every(vec![
            Language::Go,
            Language::TypeScript,
            Language::Tsx,
            Language::JavaScript,
            Language::Jsx,
            Language::Unknown,
        ])
    }

    fn span(file: FileId, i: usize) -> Span {
        let i = u32::try_from(i).expect("small index");
        Span::new(file, 10 * i, 10 * i + 7, i + 1, 2, i + 2, 9)
    }

    fn rows(lengths: &[usize]) -> usize {
        lengths.iter().copied().max().expect("at least one length")
    }

    /// Every fact family a section carries, built by hand.
    struct Facts {
        packages: Vec<PackageFact>,
        functions: Vec<FunctionFact>,
        file_metrics: Vec<FileMetricFact>,
        function_metrics: Vec<FunctionMetricFact>,
        complexity_metrics: Vec<ComplexityMetricFact>,
        imports: Vec<ImportFact>,
        resolved_imports: Vec<ResolvedImportFact>,
        module_nodes: Vec<ModuleNode>,
        module_edges: Vec<ModuleEdge>,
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
        changeset: ReviewChangeset,
        path_contexts: PathContextIndex,
        go_semantic: GoSemanticFactsOutput,
    }

    /// The facts, with stable keys from `key`. Ids that the database assigns
    /// on insertion are left zero; ids that facts refer to are the ones the
    /// database will assign.
    fn facts(key: &mut dyn FnMut(&str, usize) -> StableKeyId) -> Facts {
        let languages = languages();
        let file = |i: usize| FileId::from_raw(u32::try_from(i % languages.len()).expect("small"));
        let function = |i: usize| FunctionId::from_raw((i % languages.len()) as u64);
        let n = languages.len();

        let packages = (0..n)
            .map(|i| {
                PackageFact::new(
                    PackageId::from_raw(0),
                    file(i),
                    format!("pkg{i}"),
                    span(file(i), i),
                    languages[i],
                )
            })
            .collect();
        let functions = (0..n)
            .map(|i| {
                FunctionFact::new(
                    FunctionId::from_raw(0),
                    file(i),
                    format!("fn{i}"),
                    span(file(i), i),
                    languages[i],
                    i % 2 == 0,
                    i % 2 == 1,
                    i as u32 + 1,
                    vec![format!("callee{i}")],
                )
            })
            .collect();
        let file_metrics = (0..n)
            .map(|i| FileMetricFact::new(file(i), languages[i], 40, 30, 900, 2))
            .collect();
        let function_metrics = (0..n)
            .map(|i| {
                FunctionMetricFact::new(
                    function(i),
                    file(i),
                    format!("fn{i}"),
                    span(file(i), i),
                    languages[i],
                    12,
                    300,
                )
            })
            .collect();
        let complexity_metrics = (0..n)
            .map(|i| {
                ComplexityMetricFact::new(
                    function(i),
                    file(i),
                    format!("fn{i}"),
                    span(file(i), i),
                    languages[i],
                    i as u32 + 1,
                )
            })
            .collect();

        let syntaxes = every(vec![
            ImportSyntax::Import,
            ImportSyntax::Require,
            ImportSyntax::DynamicImport,
        ]);
        let imports = (0..rows(&[n, syntaxes.len()]))
            .map(|i| {
                ImportFact::new(
                    ImportId::from_raw(0),
                    file(i),
                    Some(format!("m{i}")),
                    format!("example.com/m{i}"),
                    span(file(i), i),
                    pick(&languages, i),
                )
                .with_syntax(pick(&syntaxes, i))
            })
            .collect::<Vec<_>>();

        let node_kinds = every(vec![
            ModuleNodeKind::File,
            ModuleNodeKind::Package,
            ModuleNodeKind::Module,
            ModuleNodeKind::External,
        ]);
        let node_count = rows(&[node_kinds.len(), n]);
        let module_nodes = (0..node_count)
            .map(|i| {
                ModuleNode::new(
                    ModuleNodeId::from_raw(i as u64),
                    pick(&node_kinds, i),
                    format!("node{i}"),
                    Some(file(i)),
                    Some(PackageId::from_raw((i % n) as u64)),
                    Some(pick(&languages, i)),
                )
            })
            .collect();
        let statuses = every(vec![
            ResolutionStatus::Resolved,
            ResolutionStatus::External,
            ResolutionStatus::Unresolved,
            ResolutionStatus::SetupMissing,
            ResolutionStatus::Dynamic,
            ResolutionStatus::Unsupported,
        ]);
        let precisions = every(vec![
            ResolutionPrecision::ExactFile,
            ResolutionPrecision::Package,
            ResolutionPrecision::ExternalPackage,
            ResolutionPrecision::Heuristic,
            ResolutionPrecision::None,
        ]);
        let reasons = every(vec![
            UnresolvedReason::NotFound,
            UnresolvedReason::SetupMissing,
            UnresolvedReason::DynamicExpression,
            UnresolvedReason::UnsupportedLanguage,
            UnresolvedReason::UnsupportedImport,
            UnresolvedReason::ResolverError,
            UnresolvedReason::OutsideWorkspace,
            UnresolvedReason::ModeDependent,
        ]);
        let resolved_count = rows(&[statuses.len(), precisions.len(), reasons.len()]);
        let resolved_imports = (0..resolved_count)
            .map(|i| {
                let mut fact = ResolvedImportFact::new(
                    ResolvedImportId::from_raw(i as u64),
                    ImportId::from_raw((i % imports.len()) as u64),
                    file(i),
                    Some(ModuleNodeId::from_raw((i % node_count) as u64)),
                    pick(&statuses, i),
                    pick(&precisions, i),
                    Some(pick(&reasons, i)),
                )
                .with_alternatives(vec![ModuleNodeId::from_raw(((i + 1) % node_count) as u64)]);
                fact.resolution_issue = Some(format!("issue{i}"));
                fact
            })
            .collect();
        let edge_kinds = every(vec![
            ModuleEdgeKind::Contains,
            ModuleEdgeKind::Imports,
            ModuleEdgeKind::DependsOn,
        ]);
        let module_edges = (0..rows(&[edge_kinds.len(), statuses.len()]))
            .map(|i| {
                ModuleEdge::new(
                    ModuleEdgeId::from_raw(i as u64),
                    ModuleNodeId::from_raw((i % node_count) as u64),
                    ModuleNodeId::from_raw(((i + 1) % node_count) as u64),
                    Some(ImportId::from_raw((i % imports.len()) as u64)),
                    Some(ResolvedImportId::from_raw((i % resolved_count) as u64)),
                    pick(&edge_kinds, i),
                    pick(&statuses, i),
                )
            })
            .collect();

        let symbol_kinds = every(vec![
            SymbolKind::Package,
            SymbolKind::Module,
            SymbolKind::File,
            SymbolKind::Function,
            SymbolKind::Method,
            SymbolKind::Class,
            SymbolKind::Interface,
            SymbolKind::TypeAlias,
            SymbolKind::Enum,
            SymbolKind::EnumMember,
            SymbolKind::Variable,
            SymbolKind::Constant,
            SymbolKind::Parameter,
            SymbolKind::Field,
            SymbolKind::Property,
            SymbolKind::Namespace,
            SymbolKind::Import,
            SymbolKind::Export,
            SymbolKind::Unknown,
        ]);
        let namespaces = every(vec![
            SymbolNamespace::Value,
            SymbolNamespace::Type,
            SymbolNamespace::Namespace,
            SymbolNamespace::Package,
            SymbolNamespace::Module,
            SymbolNamespace::Unknown,
        ]);
        let symbol_precisions = every(vec![
            SymbolPrecision::ExactSemantic,
            SymbolPrecision::ExactLocal,
            SymbolPrecision::ModuleLinked,
            SymbolPrecision::Heuristic,
            SymbolPrecision::Unresolved,
            SymbolPrecision::Ambiguous,
            SymbolPrecision::SetupMissing,
            SymbolPrecision::Unsupported,
        ]);
        let symbol_count = rows(&[
            symbol_kinds.len(),
            namespaces.len(),
            symbol_precisions.len(),
            n,
        ]);
        let symbol = |i: usize| SymbolId::from_raw((i % symbol_count) as u64);
        let symbols = (0..symbol_count)
            .map(|i| {
                SymbolFact::new(
                    symbol(i),
                    pick(&languages, i),
                    format!("sym{i}"),
                    format!("pkg.sym{i}"),
                    pick(&symbol_kinds, i),
                    pick(&namespaces, i),
                    Some(file(i)),
                    Some(PackageId::from_raw((i % n) as u64)),
                    Some(ModuleNodeId::from_raw((i % node_count) as u64)),
                    Some(symbol(i + 1)),
                    Some(span(file(i), i)),
                    i % 2 == 0,
                    key("symbol", i),
                    pick(&symbol_precisions, i),
                )
            })
            .collect();
        let definition_kinds = every(vec![
            DefinitionKind::Declaration,
            DefinitionKind::Definition,
            DefinitionKind::Import,
            DefinitionKind::Export,
            DefinitionKind::Implicit,
            DefinitionKind::Unknown,
        ]);
        let definitions = (0..rows(&[
            definition_kinds.len(),
            namespaces.len(),
            symbol_precisions.len(),
            n,
        ]))
            .map(|i| {
                DefinitionFact::new(
                    DefinitionId::from_raw(i as u64),
                    symbol(i),
                    pick(&languages, i),
                    format!("sym{i}"),
                    format!("pkg.sym{i}"),
                    pick(&definition_kinds, i),
                    pick(&namespaces, i),
                    Some(file(i)),
                    Some(PackageId::from_raw((i % n) as u64)),
                    Some(ModuleNodeId::from_raw((i % node_count) as u64)),
                    Some(symbol(i + 1)),
                    Some(span(file(i), i)),
                    i % 2 == 0,
                    i % 2 == 1,
                    key("definition", i),
                    pick(&symbol_precisions, i),
                )
            })
            .collect();
        let reference_kinds = every(vec![
            ReferenceKind::Read,
            ReferenceKind::Write,
            ReferenceKind::ReadWrite,
            ReferenceKind::Call,
            ReferenceKind::TypeUse,
            ReferenceKind::Import,
            ReferenceKind::Export,
            ReferenceKind::MemberAccess,
            ReferenceKind::Assignment,
            ReferenceKind::DeclarationUse,
            ReferenceKind::Unknown,
        ]);
        let resolution_statuses = every(vec![
            SymbolResolutionStatus::Resolved,
            SymbolResolutionStatus::Unresolved,
            SymbolResolutionStatus::Ambiguous,
            SymbolResolutionStatus::SetupMissing,
            SymbolResolutionStatus::Unsupported,
        ]);
        let references = (0..rows(&[
            reference_kinds.len(),
            resolution_statuses.len(),
            namespaces.len(),
            symbol_precisions.len(),
            n,
        ]))
            .map(|i| {
                ReferenceFact::new(
                    ReferenceId::from_raw(i as u64),
                    pick(&languages, i),
                    format!("sym{i}"),
                    format!("pkg.sym{i}"),
                    pick(&reference_kinds, i),
                    pick(&namespaces, i),
                    Some(file(i)),
                    Some(PackageId::from_raw((i % n) as u64)),
                    Some(ModuleNodeId::from_raw((i % node_count) as u64)),
                    Some(symbol(i + 1)),
                    Some(span(file(i), i)),
                    Some(symbol(i)),
                    vec![symbol(i), symbol(i + 2)],
                    key("reference", i),
                    pick(&resolution_statuses, i),
                    pick(&symbol_precisions, i),
                )
            })
            .collect();

        let branches = (0..2)
            .map(|i| {
                BranchObligation::new(
                    BranchId::from_raw(0),
                    Some(function(i)),
                    file(i),
                    span(file(i), i),
                    "err != nil".to_string(),
                    format!("edge{i}"),
                    i == 0,
                    format!("branch{i}"),
                )
            })
            .collect();
        let tests = vec![TestFact::new(
            file(0),
            Some(function(0)),
            "TestPin".to_string(),
            span(file(0), 0),
            vec!["assert".to_string()],
            2,
            1,
            vec!["case".to_string()],
            3,
        )];
        let go_type_kinds = every(vec![
            GoTypeDeclKind::Struct,
            GoTypeDeclKind::Interface,
            GoTypeDeclKind::Named,
        ]);
        let go_types = go_type_kinds
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                GoTypeDeclFact::new(
                    file(0),
                    span(file(0), i),
                    Some(format!("T{i}")),
                    *kind,
                    i % 2 == 0,
                    i % 2 == 1,
                    true,
                    i == 0,
                    Some(format!("Base{i}")),
                    Some((3, 9)),
                    1,
                )
            })
            .collect();
        let ts_components = vec![TsComponentFact::new(
            file(2),
            Some(function(2)),
            "Widget".to_string(),
            span(file(2), 2),
        )];
        let ts_classes = (0..2)
            .map(|i| TsClassFact::new(file(1), format!("C{i}"), span(file(1), i), i == 0, i == 1))
            .collect();
        let string_literals = (0..n)
            .map(|i| {
                StringLiteralFact::new(file(i), format!("text{i}"), span(file(i), i), languages[i])
            })
            .collect();
        let jsx_attributes = vec![JsxAttributeFact::new(
            file(4),
            "onClick".to_string(),
            Some("handle".to_string()),
            span(file(4), 4),
        )];
        let coverage = (0..2)
            .map(|i| {
                CoverageFact::new(
                    BranchId::from_raw(i as u64),
                    Some(i == 0),
                    "go-cover".to_string(),
                )
            })
            .collect();
        let changeset = ReviewChangeset {
            files: every(vec![
                ChangeStatus::Added,
                ChangeStatus::Modified,
                ChangeStatus::Deleted,
                ChangeStatus::Renamed,
            ])
            .into_iter()
            .enumerate()
            .map(|(i, status)| ChangedFile {
                path: format!("src/f{i}"),
                status,
                new_line_ranges: vec![(1, 3)],
            })
            .collect(),
        };
        let path_contexts = PathContextIndex::build(
            &PathContextsConfig {
                pairs: vec![PathContextPair {
                    name: "service_ports".to_string(),
                    left_before_ctx: "internal/".to_string(),
                    left_after_ctx: "/service/".to_string(),
                    right_before_ctx: "internal/".to_string(),
                    right_after_ctx: "/ports/".to_string(),
                }],
            },
            &[
                "internal/acme/service/a.go".to_string(),
                "internal/acme/ports/b.go".to_string(),
            ],
        );

        let go_semantic = go_semantic_facts(key, &|i| Some(file(i)), &|i| span(file(0), i));

        Facts {
            packages,
            functions,
            file_metrics,
            function_metrics,
            complexity_metrics,
            imports,
            resolved_imports,
            module_nodes,
            module_edges,
            symbols,
            definitions,
            references,
            branches,
            tests,
            go_types,
            ts_components,
            ts_classes,
            string_literals,
            jsx_attributes,
            coverage,
            changeset,
            path_contexts,
            go_semantic,
        }
    }

    fn go_semantic_facts(
        key: &mut dyn FnMut(&str, usize) -> StableKeyId,
        file: &dyn Fn(usize) -> Option<FileId>,
        span: &dyn Fn(usize) -> Span,
    ) -> GoSemanticFactsOutput {
        let relative = Some("src/f0.go".to_string());
        let function_kinds = every(vec![
            GoSemanticFunctionKind::Function,
            GoSemanticFunctionKind::Method,
            GoSemanticFunctionKind::Init,
        ]);
        let functions = function_kinds
            .iter()
            .enumerate()
            .map(|(i, kind)| GoSemanticFunctionFact {
                id: GoSemanticFunctionId(0),
                stable_key: key("go-function", i),
                package_id: "example.com/app".to_string(),
                package_path: "example.com/app".to_string(),
                name: format!("F{i}"),
                qualified: format!("example.com/app.F{i}"),
                signature: "func(ctx context.Context) error".to_string(),
                kind: *kind,
                receiver: Some("*Server".to_string()),
                relative_file: relative.clone(),
                file: file(0),
                span: Some(span(i)),
            })
            .collect();
        let params = (0..2)
            .map(|i| GoSemanticParamFact {
                id: GoSemanticParamId(0),
                stable_key: key("go-param", i),
                package_id: "example.com/app".to_string(),
                function: "example.com/app.F0".to_string(),
                index: i as u32,
                name: format!("p{i}"),
                type_name: "string".to_string(),
                variadic: i == 1,
                relative_file: relative.clone(),
                file: file(0),
                span: Some(span(i)),
            })
            .collect();
        let fields = (0..2)
            .map(|i| GoSemanticFieldFact {
                id: GoSemanticFieldId(0),
                stable_key: key("go-field", i),
                package_id: "example.com/app".to_string(),
                owner: "example.com/app.Server".to_string(),
                name: format!("Field{i}"),
                index: i as u32,
                field_type: "int".to_string(),
                embedded: i == 1,
                tag: Some("json:\"field\"".to_string()),
                relative_file: relative.clone(),
                file: file(0),
                span: Some(span(i)),
            })
            .collect();
        let instantiations = every(vec![GoGenericKind::Type, GoGenericKind::Func])
            .into_iter()
            .enumerate()
            .map(|(i, generic_kind)| GoSemanticInstantiationFact {
                id: GoSemanticInstantiationId(0),
                stable_key: key("go-instantiation", i),
                package_id: "example.com/app".to_string(),
                generic: format!("example.com/app.G{i}"),
                generic_kind,
                type_args: vec!["int".to_string()],
                type_name: format!("G{i}[int]"),
                relative_file: relative.clone(),
                file: file(0),
                span: Some(span(i)),
            })
            .collect();
        let method_sets = vec![GoSemanticMethodSetFact {
            id: GoSemanticMethodSetId(0),
            stable_key: key("go-method-set", 0),
            package_id: "example.com/app".to_string(),
            package_path: "example.com/app".to_string(),
            type_name: "*Server".to_string(),
            methods: vec!["Serve".to_string()],
        }];
        let implements = (0..2)
            .map(|i| GoSemanticImplementsFact {
                id: GoSemanticImplementsId(0),
                stable_key: key("go-implements", i),
                package_id: "example.com/app".to_string(),
                type_name: "Server".to_string(),
                interface: "io.Closer".to_string(),
                via_pointer: i == 1,
            })
            .collect();
        let route_functions: Vec<GoRouteFunction> = every(vec![
            GoRouteFunctionKind::Function,
            GoRouteFunctionKind::Literal,
            GoRouteFunctionKind::Factory,
            GoRouteFunctionKind::Field,
            GoRouteFunctionKind::Unknown,
        ])
        .into_iter()
        .enumerate()
        .map(|(i, kind)| GoRouteFunction {
            name: format!("example.com/app.H{i}"),
            kind,
            field: Some(format!("handler{i}")),
        })
        .collect();
        let routes = every(vec![GoRouteTransport::Http, GoRouteTransport::Message])
            .into_iter()
            .enumerate()
            .map(|(i, transport)| GoSemanticRouteFact {
                id: GoSemanticRouteId(0),
                stable_key: key("go-route", i),
                framework: "net/http".to_string(),
                transport,
                method: "GET".to_string(),
                path: format!("/r{i}"),
                path_complete: i == 0,
                registered_path: format!("/r{i}"),
                name: Some(format!("route{i}")),
                handlers: route_functions.clone(),
                middleware: route_functions.clone(),
                middleware_complete: i == 1,
                routers: vec!["mux".to_string()],
                router_roots: vec!["main.mux".to_string()],
                function: "example.com/app.F0".to_string(),
                relative_file: relative.clone(),
                file: file(0),
                span: Some(span(i)),
            })
            .collect();
        let route_serves = vec![GoSemanticRouteServeFact {
            id: GoSemanticRouteServeId(0),
            stable_key: key("go-route-serve", 0),
            function: "example.com/app.main".to_string(),
            router_roots: vec!["main.mux".to_string()],
            relative_file: relative,
            file: file(0),
            span: Some(span(0)),
        }];
        GoSemanticFactsOutput {
            functions,
            params,
            fields,
            instantiations,
            method_sets,
            implements,
            routes,
            route_serves,
            ..GoSemanticFactsOutput::default()
        }
    }

    /// A database holding every fact family a snapshot section carries.
    fn database() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        // A test database shares the process-wide test interner, whose ids
        // depend on which tests ran first; this one owns its keys. Every key
        // the facts carry is interned before any fact is stored, so their ids
        // do not depend on the keys fact metadata interns.
        db.stable_keys = StableKeyInterner::default();
        let interner = db.stable_key_interner();
        let mut key = |family: &str, i: usize| interner.intern(format!("pin:{family}:{i:02}"));
        let facts = facts(&mut key);

        for (name, sample) in [
            ("packages", serde_json::to_value(&facts.packages)),
            ("functions", serde_json::to_value(&facts.functions)),
            ("file_metrics", serde_json::to_value(&facts.file_metrics)),
            (
                "function_metrics",
                serde_json::to_value(&facts.function_metrics),
            ),
            (
                "complexity_metrics",
                serde_json::to_value(&facts.complexity_metrics),
            ),
            ("imports", serde_json::to_value(&facts.imports)),
            (
                "resolved_imports",
                serde_json::to_value(&facts.resolved_imports),
            ),
            ("module_nodes", serde_json::to_value(&facts.module_nodes)),
            ("module_edges", serde_json::to_value(&facts.module_edges)),
            ("symbols", serde_json::to_value(&facts.symbols)),
            ("definitions", serde_json::to_value(&facts.definitions)),
            ("references", serde_json::to_value(&facts.references)),
            ("branches", serde_json::to_value(&facts.branches)),
            ("tests", serde_json::to_value(&facts.tests)),
            ("go_types", serde_json::to_value(&facts.go_types)),
            ("ts_components", serde_json::to_value(&facts.ts_components)),
            ("ts_classes", serde_json::to_value(&facts.ts_classes)),
            (
                "string_literals",
                serde_json::to_value(&facts.string_literals),
            ),
            (
                "jsx_attributes",
                serde_json::to_value(&facts.jsx_attributes),
            ),
            ("coverage", serde_json::to_value(&facts.coverage)),
            ("changeset", serde_json::to_value(&facts.changeset)),
            ("path_contexts", serde_json::to_value(&facts.path_contexts)),
            (
                "go_semantic_functions",
                serde_json::to_value(&facts.go_semantic.functions),
            ),
            (
                "go_semantic_params",
                serde_json::to_value(&facts.go_semantic.params),
            ),
            (
                "go_semantic_fields",
                serde_json::to_value(&facts.go_semantic.fields),
            ),
            (
                "go_semantic_instantiations",
                serde_json::to_value(&facts.go_semantic.instantiations),
            ),
            (
                "go_semantic_method_sets",
                serde_json::to_value(&facts.go_semantic.method_sets),
            ),
            (
                "go_semantic_implements",
                serde_json::to_value(&facts.go_semantic.implements),
            ),
            (
                "go_semantic_routes",
                serde_json::to_value(&facts.go_semantic.routes),
            ),
            (
                "go_semantic_route_serves",
                serde_json::to_value(&facts.go_semantic.route_serves),
            ),
        ] {
            assert_filled(name, &sample.expect("facts serialize"));
        }

        let extensions = ["go", "ts", "tsx", "js", "jsx", "txt"];
        for (i, (language, extension)) in languages().into_iter().zip(extensions).enumerate() {
            let relative = format!("src/f{i}.{extension}");
            let id = db.add_source_file(
                PathBuf::from(format!("/repo/{relative}")),
                relative,
                language,
                Arc::from(format!("// file {i}\n")),
                format!("hash{i}"),
            );
            assert_eq!(id, FileId::from_raw(i as u32));
        }
        for fact in facts.packages {
            db.push_package(fact);
        }
        for fact in facts.functions {
            db.push_function(fact);
        }
        for fact in facts.imports {
            db.push_import(fact);
        }
        for fact in facts.branches {
            db.push_branch(fact);
        }
        for fact in facts.tests {
            db.push_test(fact);
        }
        for fact in facts.go_types {
            db.push_go_type(fact);
        }
        for fact in facts.coverage {
            db.push_coverage(fact);
        }
        for fact in facts.ts_components {
            db.push_ts_component(fact);
        }
        for fact in facts.ts_classes {
            db.push_ts_class(fact);
        }
        for fact in facts.string_literals {
            db.push_string_literal(fact);
        }
        for fact in facts.jsx_attributes {
            db.push_jsx_attribute(fact);
        }
        db.replace_metric_facts(
            facts.file_metrics,
            facts.function_metrics,
            facts.complexity_metrics,
        );
        db.replace_module_graph_facts(
            facts.resolved_imports,
            facts.module_nodes,
            facts.module_edges,
        );
        db.replace_symbol_graph_facts(facts.symbols, facts.definitions, facts.references);
        db.replace_go_semantic_facts(facts.go_semantic)
            .expect("Go semantic facts are valid");
        db.set_changeset(facts.changeset);
        db.set_path_contexts(facts.path_contexts);
        db
    }

    /// Every fact family selected.
    fn every_section() -> SnapshotFactSelection {
        SnapshotFactSelection {
            source_text: true,
            changed_source_text: true,
            packages: true,
            functions: true,
            file_metrics: true,
            function_metrics: true,
            complexity_metrics: true,
            imports: true,
            resolved_imports: true,
            module_graph: true,
            symbols: true,
            references: true,
            branches: true,
            tests: true,
            go_type_decls: true,
            ts_components: true,
            ts_classes: true,
            string_literals: true,
            jsx_attributes: true,
            coverage: true,
            changeset: true,
            call_graph: true,
            go_types: true,
            routes: true,
        }
    }

    fn header(kind: RuleKind) -> SnapshotHeader {
        let settings: BTreeMap<String, WireTomlValue> = every(vec![
            WireTomlValue::String("on".to_string()),
            WireTomlValue::Integer(-3),
            WireTomlValue::Float(1.5),
            WireTomlValue::Boolean(true),
            WireTomlValue::Datetime("1979-05-27T07:32:00Z".parse().expect("datetime")),
            WireTomlValue::Array(vec![WireTomlValue::Integer(1)]),
            WireTomlValue::Table(BTreeMap::from([(
                "nested".to_string(),
                WireTomlValue::Boolean(false),
            )])),
        ])
        .into_iter()
        .enumerate()
        .map(|(i, value)| (format!("setting{i}"), value))
        .collect();
        let options = every(vec![Severity::Info, Severity::Warn, Severity::Error])
            .into_iter()
            .enumerate()
            .map(|(i, severity)| {
                (
                    format!("local/rule{i}"),
                    WireRuleOptions {
                        severity: Some(severity),
                        files: vec!["src/**".to_string()],
                        allow_files: vec!["src/gen/**".to_string()],
                        allow: vec!["fmt".to_string()],
                        max: Some(i as u32 + 1),
                        deny: vec!["unsafe".to_string()],
                        forbidden_imports: BTreeMap::from([(
                            "domain".to_string(),
                            vec!["infra".to_string()],
                        )]),
                        settings: settings.clone(),
                    },
                )
            })
            .collect();
        let capability_support = CapabilitySupportView::new(
            every(vec![
                CapabilitySupportStatus::Supported,
                CapabilitySupportStatus::Unsupported,
                CapabilitySupportStatus::SetupMissing,
            ])
            .into_iter()
            .enumerate()
            .map(|(i, status)| CapabilitySupport {
                capability: format!("capability{i}"),
                language: Some(pick(&languages(), i)),
                status,
                rules: vec!["local/rule0".to_string()],
                reason: Some("reason".to_string()),
                hint: Some("hint".to_string()),
                docs_path: Some("docs/facts/x.md".to_string()),
            })
            .collect(),
        );
        let completeness = CompletenessView::new(
            every(vec![
                CapabilityCompletenessStatus::Complete,
                CapabilityCompletenessStatus::BudgetExceeded,
                CapabilityCompletenessStatus::ProviderFailed,
                CapabilityCompletenessStatus::Degraded,
                CapabilityCompletenessStatus::Unknown,
            ])
            .into_iter()
            .enumerate()
            .map(|(i, status)| {
                CapabilityCompleteness::new(
                    format!("capability{i}"),
                    status,
                    Some("reason".to_string()),
                    vec!["local/rule0".to_string()],
                )
            })
            .collect(),
        );
        let header = SnapshotHeader {
            jobs_threads: 3,
            parallel: true,
            kind,
            exact_enabled: BTreeSet::from(["local/rule0".to_string()]),
            options,
            capability_support,
            completeness,
            runtime_blocked_rules: BTreeSet::from(["local/rule1".to_string()]),
            unavailable_capabilities: BTreeSet::from(["coverage_facts".to_string()]),
            timings_nanos: Some(BTreeMap::from([("syntax".to_string(), 1_500)])),
            go_semantic_route_budget_steps: Some(11),
            has_source_text: true,
        };
        assert_filled("header", &header);
        header
    }

    /// Call edges of every precision and algorithm. The call-graph section is
    /// derived from refined call facts, which only analysis produces, so the
    /// type it carries is sampled directly.
    fn call_edges() -> Vec<SnapshotCallEdge> {
        let precisions = every(vec![
            CallEdgePrecision::Exact,
            CallEdgePrecision::SetupAware,
            CallEdgePrecision::Conservative,
            CallEdgePrecision::Heuristic,
        ]);
        let algorithms = every(vec![
            CallEdgeAlgorithm::Static,
            CallEdgeAlgorithm::VariableTypeAnalysis,
            CallEdgeAlgorithm::ClassHierarchy,
            CallEdgeAlgorithm::TypeHierarchy,
            CallEdgeAlgorithm::Syntactic,
            CallEdgeAlgorithm::PointsTo,
            CallEdgeAlgorithm::Summary,
            CallEdgeAlgorithm::Model,
            CallEdgeAlgorithm::Recorded,
            CallEdgeAlgorithm::Reviewed,
        ]);
        let edges: Vec<SnapshotCallEdge> = (0..rows(&[precisions.len(), algorithms.len()]))
            .map(|i| SnapshotCallEdge {
                caller: FunctionId::from_raw(i as u64),
                function: Some(FunctionId::from_raw(i as u64 + 1)),
                symbol: Some(SymbolId::from_raw(i as u64)),
                label: format!("callee{i}"),
                file: FileId::from_raw(0),
                span: span(FileId::from_raw(0), i),
                precision: pick(&precisions, i),
                algorithm: pick(&algorithms, i),
            })
            .collect();
        assert_filled("call_edges", &edges);
        edges
    }

    /// Each section's payload, by its `SEC_*` name. Sections whose content
    /// is derived rather than stored are checked to carry the sampled type, and
    /// the sample stands in for them.
    fn section_samples(sections: &[(u8, Vec<u8>)], db: &AnalysisDb) -> Vec<(String, Vec<u8>)> {
        let declared = declared_sections();
        let written: BTreeSet<u8> = sections.iter().map(|(id, _)| *id).collect();
        let unwritten: Vec<&str> = declared
            .iter()
            .filter(|(id, _)| !written.contains(id) && **id != SEC_CALL_GRAPH_CORRECTIONS)
            .map(|(_, name)| *name)
            .collect();
        assert!(
            unwritten.is_empty(),
            "the fixture writes no {unwritten:?} section: fill the facts it carries so its encoding is pinned"
        );
        // Only a corrected call graph has this section, and the fixture has no
        // call graph.
        let corrections = CallGraphCorrections::for_test(call_edges());
        let corrections = crate::bin_codec::fast_to_vec_with_capacity(&corrections, 1024)
            .expect("encode corrections");
        sections
            .iter()
            .map(|(id, payload)| {
                let name = declared
                    .get(id)
                    .unwrap_or_else(|| panic!("section id {id} has no SEC_ declaration"));
                let payload = match *id {
                    // Stable keys hold every interned key, including the ones
                    // fact metadata interns.
                    SEC_STABLE_KEYS => {
                        let keys: Vec<String> = crate::bin_codec::fast_from_slice(payload)
                            .expect("stable keys decode as a list of strings");
                        assert_eq!(keys, db.stable_key_interner().export_keys());
                        let sample = vec!["pin:key:00".to_string(), "pin:key:01".to_string()];
                        crate::bin_codec::fast_to_vec_with_capacity(&sample, 64)
                            .expect("encode stable keys")
                    }
                    SEC_CALL_GRAPH => {
                        let edges: Vec<SnapshotCallEdge> =
                            crate::bin_codec::fast_from_slice(payload)
                                .expect("call graph decodes as call edges");
                        assert!(edges.is_empty(), "the fixture holds no refined call facts");
                        crate::bin_codec::fast_to_vec_with_capacity(&call_edges(), 1024)
                            .expect("encode call edges")
                    }
                    _ => payload.clone(),
                };
                (format!("SEC_{name}"), payload)
            })
            .chain([("SEC_CALL_GRAPH_CORRECTIONS".to_string(), corrections)])
            .collect()
    }

    #[test]
    fn every_snapshot_section_is_pinned_to_the_protocol_version() {
        let db = database();
        let mut samples = Vec::new();
        let mut sections = Vec::new();
        for kind in every(vec![RuleKind::Check, RuleKind::Review]) {
            let mut bytes = Vec::new();
            write_snapshot_to_writer(&mut bytes, &header(kind), &db, every_section())
                .expect("encode snapshot");
            let layout = snapshot_layout::parse(&bytes);
            samples.push((format!("header/{kind:?}"), layout.header));
            sections = layout.sections;
        }
        samples.extend(section_samples(&sections, &db));
        assert_pinned(b"snapshot-section", &samples, SECTION_PINS);
    }
}

/// Every RPC message, in both directions, as the frames that carry them, and
/// the host's self-description the engine reads before choosing to run it.
mod messages {
    use std::collections::BTreeMap;

    use super::{assert_covers, assert_filled, assert_pinned, every, variant_of};
    use crate::core::{Capabilities, FileId, RuleKind, RuleMeta};
    use crate::diagnostics::{
        Diagnostic, Evidence, Fix, Label, Severity, StructuredEvidenceV1, Suggestion, TextRange,
    };
    use crate::rule_manifest::FactViewRequirement;
    use crate::sdk::dataflow::{
        Flow, FlowAnswer, FlowPrecision, FlowSink, FlowSource, FlowSpec, FlowStep, FlowUnknown,
        FlowValueKind,
    };
    use crate::sdk::policy::{
        ArgumentBinding, BarrierPattern, EventPattern, FlowQuery, GuardPattern, GuardQuery,
        LifecycleQuery, PolicyConfidence, PolicyOperation, PolicyOutcome, PolicyPrecision,
        PolicyResult, PolicyStatus, PolicyViolation, ReachQuery, SinkPattern, SourcePattern,
    };
    use crate::snapshot_protocol::{
        ChildMessage, EngineQueryRequest, EngineQueryResponse, HOST_INFO_MAGIC, HostExecutionMode,
        HostInfo, HostRuleEntry, RuleRunWireResponse, SNAPSHOT_PROTOCOL_VERSION, write_frame,
    };

    /// The hash of each message frame and host description, by name.
    const MESSAGE_PINS: &[(&str, &str)] = &[
        (
            "host/Query/EventsMatching",
            "a495aa5af34d52c6c6a58208aac07117",
        ),
        (
            "host/Query/EventsMatching#1",
            "2b830bbde99ab081eb0fa09cfd20feb7",
        ),
        (
            "host/Query/CallsForbiddenReachable",
            "f8f4b9d8791b7f6a88f19531cbe95e1c",
        ),
        (
            "host/Query/CallsForbiddenReachable#1",
            "aefb8c8abb0da1c8824fb09877973822",
        ),
        (
            "host/Query/CallsForbiddenReachable#2",
            "e948624a56f3ef2b08de055fb842e607",
        ),
        (
            "host/Query/ControlFlowMissingGuard",
            "176710a8296fd7651a154acc946ff481",
        ),
        (
            "host/Query/ControlFlowGuardOutcomes",
            "91d455f567afd541665e03781942033f",
        ),
        (
            "host/Query/ControlFlowMissingCleanup",
            "f367194e59ef611eeec624a5896e6f61",
        ),
        (
            "host/Query/DataFlowForbidden",
            "9ed61595511ce85b07688afd4bb59dd8",
        ),
        (
            "host/Query/DataFlowForbidden#1",
            "4a0d3496a5a11e2f24f0d38dcec12d00",
        ),
        (
            "host/Query/DataFlowFlows",
            "897a4f043c452c28543a055f0b6804ed",
        ),
        ("host/Done", "fdcff3f8314366400f8b9153259f1be8"),
        ("engine/Violations", "f005e96d660282529bc762e98ae139ad"),
        ("engine/Outcomes", "fa410b286cfa15a308009623d2246a86"),
        ("engine/Flows", "d50734ea4bb15ca9acdabeeeaedec9b0"),
        ("host-info/Embedded", "1080226d00b8dd165784c9643ca96040"),
        ("host-info/ThinSdk", "7486ba47a5741efefa873288ae31983a"),
    ];

    fn evidence() -> StructuredEvidenceV1 {
        StructuredEvidenceV1::try_from_value(serde_json::json!({
            "version": 1,
            "bundle": {
                "id": 0,
                "stable_key": "bundle:pin",
                "diagnostic_stable_key": "diagnostic:pin",
                "status": "Present",
                "precision": "Exact",
                "provenance": "Query",
                "validation": "RendererValidated",
                "confidence": "High",
                "replay_key": "replay:pin",
            },
            "paths": [{
                "id": 0,
                "stable_key": "path:pin",
                "rank": 0,
                "status": "Present",
                "hidden_node_count": 0,
                "nodes": [0, 1],
                "edges": [{
                    "id": 0,
                    "stable_key": "edge:pin",
                    "kind": "Call",
                    "status": "Present",
                    "precision": "Exact",
                    "provenance": "Query",
                    "validation": "RendererValidated",
                    "confidence": "High",
                    "summary_stable_key": "summary:pin",
                    "expansion": { "state": "none" },
                    "location": {
                        "uri": "src/app.go",
                        "range": { "start_line": 1, "start_col": 1, "end_line": 1, "end_col": 5 },
                    },
                }],
                "omitted_regions": [],
                "total_edges": 1,
                "rendered_edges": 1,
                "edges_truncated": false,
            }],
            "unknowns": [],
            "omitted_regions": [],
            "limits": {
                "max_paths": 5,
                "max_edges_per_path": 96,
                "max_unknowns": 32,
                "max_omitted_regions": 32,
                "total_paths": 1,
                "rendered_paths": 1,
                "paths_truncated": false,
                "total_unknowns": 0,
                "rendered_unknowns": 0,
                "unknowns_truncated": false,
                "total_omitted_regions": 0,
                "rendered_omitted_regions": 0,
                "omitted_regions_truncated": false,
            },
        }))
        .expect("valid evidence")
    }

    fn range() -> TextRange {
        TextRange::new(1, 2, 3, 4)
    }

    fn event_patterns() -> Vec<EventPattern> {
        let patterns = vec![
            EventPattern::call("db.Open"),
            EventPattern::write_field("Conn.closed"),
        ];
        assert_covers(&patterns.iter().map(EventPattern::kind).collect::<Vec<_>>());
        patterns
    }

    fn guard_query() -> GuardQuery {
        let guard = GuardPattern::call_any(["auth.Check"]);
        assert_covers(&[guard.kind()]);
        GuardQuery {
            event: EventPattern::call("db.Exec"),
            guard,
            max_depth: 4,
            max_paths: 2,
            minimum_precision: PolicyPrecision::Conservative,
            report_unknown_coverage: true,
            require_checked_error: true,
            argument_binding: Some(ArgumentBinding::new(0, 1)),
        }
    }

    /// Data-flow queries covering every source, sink and barrier kind; the
    /// first fills every field.
    fn flow_queries() -> Vec<FlowQuery> {
        let queries = vec![
            FlowQuery {
                source: SourcePattern::secret_like(["token"]),
                sink: SinkPattern::call_argument("exec.Command", 0),
                barriers: BarrierPattern::call_any(["shell.Quote"]),
                max_depth: 6,
                max_paths: 3,
                minimum_precision: PolicyPrecision::Heuristic,
            },
            FlowQuery {
                source: SourcePattern::http_request(),
                sink: SinkPattern::logger(),
                barriers: BarrierPattern::none(),
                max_depth: 6,
                max_paths: 3,
                minimum_precision: PolicyPrecision::Exact,
            },
        ];
        assert_covers(&queries.iter().map(|q| q.source.kind()).collect::<Vec<_>>());
        assert_covers(&queries.iter().map(|q| q.sink.kind()).collect::<Vec<_>>());
        assert_covers(
            &queries
                .iter()
                .map(|q| q.barriers.kind())
                .collect::<Vec<_>>(),
        );
        queries
    }

    fn flow_spec() -> FlowSpec {
        let sources = vec![
            FlowSource::model("http_request"),
            FlowSource::call_result("os.Getenv"),
            FlowSource::call_argument_pointee("json.Unmarshal", 1),
            FlowSource::parameter_of_type("*http.Request"),
            FlowSource::named(["password"]),
            FlowSource::callback_parameter("http.HandleFunc", 1, 1),
        ];
        assert_covers(&sources.iter().map(|s| s.kind.clone()).collect::<Vec<_>>());
        let sinks = vec![
            FlowSink::model("sql"),
            FlowSink::call("log.Print"),
            FlowSink::call_argument("exec.Command", 0),
            FlowSink::returned(),
        ];
        assert_covers(&sinks.iter().map(|s| s.kind.clone()).collect::<Vec<_>>());
        let mut spec = FlowSpec::new()
            .sanitizer("html.EscapeString")
            .deeper_paths();
        for source in sources {
            spec = spec.source(source);
        }
        for sink in sinks {
            spec = spec.sink(sink);
        }
        for kind in every(vec![
            FlowValueKind::Context,
            FlowValueKind::Boolean,
            FlowValueKind::Number,
        ]) {
            spec = spec.untracked(kind);
        }
        spec
    }

    /// Every query a host asks, covering each variant and the variants of
    /// the patterns they carry.
    fn requests() -> Vec<EngineQueryRequest> {
        let confidences = every(vec![
            PolicyConfidence::High,
            PolicyConfidence::Medium,
            PolicyConfidence::Low,
        ]);
        let mut requests: Vec<EngineQueryRequest> = event_patterns()
            .into_iter()
            .map(EngineQueryRequest::EventsMatching)
            .collect();
        requests.extend(confidences.into_iter().map(|minimum_confidence| {
            EngineQueryRequest::CallsForbiddenReachable(ReachQuery {
                target: EventPattern::call("os.Exit"),
                roots: event_patterns(),
                include_tests: true,
                max_depth: 8,
                max_paths: 2,
                minimum_precision: PolicyPrecision::SetupAware,
                minimum_confidence,
            })
        }));
        requests.push(EngineQueryRequest::ControlFlowMissingGuard(guard_query()));
        requests.push(EngineQueryRequest::ControlFlowGuardOutcomes(guard_query()));
        requests.push(EngineQueryRequest::ControlFlowMissingCleanup(
            LifecycleQuery {
                start: EventPattern::call("os.Open"),
                cleanup: EventPattern::call("os.File.Close"),
                require_error_cleanup: true,
                max_depth: 4,
                max_paths: 2,
                minimum_precision: PolicyPrecision::Syntax,
                report_unknown_coverage: true,
            },
        ));
        requests.extend(
            flow_queries()
                .into_iter()
                .map(EngineQueryRequest::DataFlowForbidden),
        );
        requests.push(EngineQueryRequest::DataFlowFlows(flow_spec()));
        assert_covers(&requests);
        requests
    }

    /// Violations covering every operation, status and precision.
    fn violations() -> Vec<PolicyViolation> {
        let operations = every(vec![
            PolicyOperation::EventsMatching,
            PolicyOperation::CallsForbiddenReachable,
            PolicyOperation::ControlFlowMissingGuard,
            PolicyOperation::ControlFlowGuardOutcomes,
            PolicyOperation::ControlFlowMissingCleanup,
            PolicyOperation::DataFlowForbidden,
        ]);
        let statuses = every(vec![
            PolicyStatus::Exact,
            PolicyStatus::Heuristic,
            PolicyStatus::Unknown,
            PolicyStatus::Unsupported,
            PolicyStatus::BudgetExceeded,
        ]);
        let precisions = every(vec![
            PolicyPrecision::Exact,
            PolicyPrecision::SetupAware,
            PolicyPrecision::Syntax,
            PolicyPrecision::Conservative,
            PolicyPrecision::Heuristic,
            PolicyPrecision::Unknown,
        ]);
        let count = operations.len().max(statuses.len()).max(precisions.len());
        (0..count)
            .map(|i| {
                PolicyViolation::new(
                    super::pick(&operations, i),
                    format!("digest{i}"),
                    "src/app.go",
                    range(),
                    super::pick(&statuses, i),
                    super::pick(&precisions, i),
                    vec![("hop".to_string(), format!("step{i}"))],
                )
                .with_structured_evidence(Ok(evidence()))
            })
            .collect()
    }

    fn flow_unknowns() -> Vec<FlowUnknown> {
        every(vec![
            FlowUnknown::UnitBudget {
                unit: "example.com/app".to_string(),
            },
            FlowUnknown::Deadline,
            FlowUnknown::CallDepth {
                function: "example.com/app.deep".to_string(),
            },
            FlowUnknown::UnresolvedCall {
                function: "example.com/app.run".to_string(),
                line: 12,
            },
            FlowUnknown::NoProgram,
            FlowUnknown::LeavesProgram {
                function: "src/app.ts#handle".to_string(),
                line: 13,
                callee: Some("some-package#clean".to_string()),
            },
            FlowUnknown::UnknownOrigin {
                function: "src/app.ts#handle".to_string(),
                line: 14,
            },
            FlowUnknown::UntrackedValue {
                function: "src/app.ts#handle".to_string(),
                line: 15,
                construct: "eval".to_string(),
            },
            FlowUnknown::NoModel {
                kind: "sql".to_string(),
            },
        ])
    }

    fn step(i: u32) -> FlowStep {
        FlowStep {
            file: Some(FileId::from_raw(0)),
            path: "src/app.go".to_string(),
            line: i + 1,
            column: 2,
            function: "example.com/app.handle".to_string(),
        }
    }

    /// Every answer an engine returns, covering each variant and the variants
    /// of the results they carry.
    fn responses() -> Vec<EngineQueryResponse> {
        let outcomes = every(vec![
            PolicyOutcome::Covered,
            PolicyOutcome::Violation,
            PolicyOutcome::Unknown,
            PolicyOutcome::NotAnalyzed,
        ]);
        let flows = every(vec![
            FlowPrecision::Exact,
            FlowPrecision::SetupAware,
            FlowPrecision::Conservative,
            FlowPrecision::Heuristic,
        ])
        .into_iter()
        .map(|precision| Flow {
            source: step(0),
            sink: step(2),
            sink_argument: Some(1),
            steps: vec![step(0), step(1), step(2)],
            precision,
            unknowns: flow_unknowns(),
        })
        .collect();
        let responses = vec![
            EngineQueryResponse::Violations {
                items: violations(),
                observed_events: 7,
            },
            EngineQueryResponse::Outcomes {
                items: outcomes
                    .into_iter()
                    .zip(violations())
                    .map(|(outcome, violation)| PolicyResult::new(outcome, violation))
                    .collect(),
                observed_events: 3,
            },
            EngineQueryResponse::Flows {
                answer: FlowAnswer {
                    flows,
                    unknowns: flow_unknowns(),
                },
            },
        ];
        assert_covers(&responses);
        responses
    }

    fn diagnostic(severity: Severity) -> Diagnostic {
        Diagnostic {
            rule_id: "local/rule0".to_string(),
            severity,
            file: "src/app.go".to_string(),
            range: range(),
            message: "message".to_string(),
            labels: vec![Label {
                range: range(),
                message: "label".to_string(),
            }],
            help: Some("help".to_string()),
            evidence: vec![Evidence::new("hop", "step")],
            evidence_v1: Some(evidence()),
            evidence_bundle: None,
            suggestions: vec![Suggestion {
                message: "suggestion".to_string(),
            }],
            fix: Some(Fix {
                message: "fix".to_string(),
                replacement: Some("replacement".to_string()),
            }),
            stable_fingerprint: "fingerprint".to_string(),
        }
    }

    /// Every message a host sends: each query, then its diagnostics.
    fn child_messages() -> Vec<ChildMessage> {
        let mut messages: Vec<ChildMessage> =
            requests().into_iter().map(ChildMessage::Query).collect();
        messages.push(ChildMessage::Done(RuleRunWireResponse {
            diagnostics: every(vec![Severity::Info, Severity::Warn, Severity::Error])
                .into_iter()
                .map(diagnostic)
                .collect(),
            observed_events: BTreeMap::from([("local/rule0".to_string(), 4)]),
            timings_nanos: BTreeMap::from([("local/rule0".to_string(), 1_500)]),
        }));
        assert_covers(&messages);
        messages
    }

    /// Host descriptions covering every execution mode and rule entry.
    fn host_infos() -> Vec<HostInfo> {
        let meta = |i: usize, kind: RuleKind| RuleMeta {
            id: format!("local/rule{i}"),
            description: "description".to_string(),
            severity: Severity::Warn,
            kind,
        };
        let fact_views = vec![FactViewRequirement {
            view_type: "Imports".to_string(),
            canonical_path: "polint::sdk::facts::Imports".to_string(),
            capability: "imports".to_string(),
            parameter_name: "imports".to_string(),
        }];
        let entries = vec![
            HostRuleEntry::Rule {
                meta: meta(0, RuleKind::Check),
                capabilities: Capabilities {
                    imports: true,
                    ..Capabilities::default()
                },
                fact_views: fact_views.clone(),
            },
            HostRuleEntry::MetaPanic,
            HostRuleEntry::CapabilitiesPanic {
                meta: meta(2, RuleKind::Review),
                fact_views,
            },
        ];
        assert_covers(&entries);
        every(vec![
            HostExecutionMode::Embedded,
            HostExecutionMode::ThinSdk,
        ])
        .into_iter()
        .map(|mode| HostInfo {
            magic: HOST_INFO_MAGIC.to_string(),
            protocol_version: SNAPSHOT_PROTOCOL_VERSION,
            sdk_version: "0.0.0-pin".to_string(),
            mode,
            entries: entries.clone(),
        })
        .collect()
    }

    fn frame<T: serde::Serialize>(message: &T) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, message).expect("write frame");
        bytes
    }

    /// `name`, numbered when an earlier sample took it.
    fn unique(name: String, samples: &[(String, Vec<u8>)]) -> String {
        let taken = samples
            .iter()
            .filter(|(sample, _)| sample == &name || sample.starts_with(&format!("{name}#")))
            .count();
        if taken == 0 {
            name
        } else {
            format!("{name}#{taken}")
        }
    }

    #[test]
    fn every_rpc_message_is_pinned_to_the_protocol_version() {
        let mut samples: Vec<(String, Vec<u8>)> = Vec::new();
        let mut first = std::collections::BTreeSet::new();
        for message in child_messages() {
            let name = match &message {
                ChildMessage::Query(request) => format!("host/Query/{}", variant_of(request)),
                ChildMessage::Done(_) => "host/Done".to_string(),
            };
            if first.insert(name.clone()) {
                assert_filled(&name, &message);
            }
            let name = unique(name, &samples);
            samples.push((name, frame(&message)));
        }
        for response in responses() {
            let name = format!("engine/{}", variant_of(&response));
            assert_filled(&name, &response);
            samples.push((name, frame(&response)));
        }
        for info in host_infos() {
            let name = format!("host-info/{:?}", info.mode);
            assert_filled(&name, &info);
            samples.push((name, serde_json::to_vec(&info).expect("host info encodes")));
        }
        assert_pinned(b"snapshot-message", &samples, MESSAGE_PINS);
    }
}
