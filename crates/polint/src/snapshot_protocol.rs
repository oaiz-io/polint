//! Wire protocol between the `polint` engine binary and thin-SDK rule-host
//! binaries (`polint` built without the `engine` feature).
//!
//! The engine discovers a rule host's registered rules via `--host-info`
//! (`__polint-host-info`), runs the full analysis pipeline in-process, writes
//! a selective `PLB1` snapshot containing only the fact families requested by
//! enabled rules, and drives `__polint-run-snapshot <path>`. Policy and
//! data-flow queries (`Events`, `Calls`, `ControlFlow`, `DataFlow`) execute
//! synchronously against the engine's `AnalysisDb` over framed stdin/stdout
//! RPC only when a rule calls them.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(feature = "engine")]
use std::path::Path;
#[cfg(not(feature = "engine"))]
use std::path::PathBuf;
#[cfg(not(feature = "engine"))]
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[cfg(not(feature = "engine"))]
use crate::core::go_semantic_facts::{
    GoSemanticFieldFact, GoSemanticFunctionFact, GoSemanticImplementsFact,
    GoSemanticInstantiationFact, GoSemanticMethodSetFact, GoSemanticParamFact, GoSemanticRouteFact,
    GoSemanticRouteServeFact,
};
#[cfg(not(feature = "engine"))]
use crate::core::{
    BranchObligation, ComplexityMetricFact, CoverageFact, DefinitionFact, FileMetricFact,
    FunctionFact, FunctionMetricFact, GoTypeDeclFact, ImportFact, JsxAttributeFact, ModuleEdge,
    ModuleNode, PackageFact, ReferenceFact, ResolvedImportFact, ReviewChangeset, SourceFile,
    StringLiteralFact, SymbolFact, TestFact, TsClassFact, TsComponentFact,
};
use crate::core::{
    Capabilities, CapabilitySupportView, CompletenessView, FileId, FunctionId, Language, Rule,
    RuleKind, RuleMeta, RuleOptions, Span, SymbolId,
};
use crate::diagnostics::{Diagnostic, Severity};
#[cfg(not(feature = "engine"))]
use crate::path_context::PathContextIndex;
use crate::rule_manifest::FactViewRequirement;
use crate::sdk::facts::{CallEdgeAlgorithm, CallEdgePrecision, FlowAnswer, FlowSpec};
use crate::sdk::policy::{
    EventPattern, FlowQuery, GuardQuery, LifecycleQuery, PolicyResult, PolicyViolation, ReachQuery,
};

pub(crate) const HOST_INFO_MAGIC: &str = "polint-host-info-v1";
pub(crate) const SNAPSHOT_PROTOCOL_VERSION: u32 = 1;
/// Hidden `polint` subcommand a thin-SDK rule host asks before it delegates a
/// directly invoked `check`, so it never hands work to an engine that cannot
/// run it.
pub(crate) const ENGINE_INFO_SUBCOMMAND: &str = "__polint-engine-info";
pub(crate) const ENGINE_INFO_MAGIC: &str = "polint-engine-info-v1";

/// What an engine binary reports about the snapshot protocol it speaks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EngineInfo {
    pub(crate) magic: String,
    pub(crate) protocol_version: u32,
    pub(crate) version: String,
}

impl EngineInfo {
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    pub(crate) fn current() -> Self {
        Self {
            magic: ENGINE_INFO_MAGIC.to_string(),
            protocol_version: SNAPSHOT_PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// Whether this engine runs hosts built against this SDK's protocol.
    #[cfg_attr(feature = "engine", allow(dead_code))]
    pub(crate) fn runs_this_sdk(&self) -> bool {
        self.magic == ENGINE_INFO_MAGIC && self.protocol_version == SNAPSHOT_PROTOCOL_VERSION
    }
}

/// The fields of a host's [`HostInfo`] that every protocol version keeps, read
/// before the rest so a host of another protocol is recognised and named
/// rather than mistaken for a host without one.
#[cfg(feature = "engine")]
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HostInfoHeader {
    pub(crate) magic: String,
    pub(crate) protocol_version: u32,
    #[serde(default)]
    pub(crate) sdk_version: String,
    #[serde(default)]
    pub(crate) mode: Option<serde_json::Value>,
}
const SNAPSHOT_FILE_MAGIC: [u8; 4] = *b"PLSN";
const FRAME_MAGIC: [u8; 4] = *b"PLI1";
const MAX_FRAME_BYTES: usize = 512 * 1024 * 1024;

const SEC_FILES_META: u8 = 1;
const SEC_SOURCE_BLOB: u8 = 2;
const SEC_PATH_CONTEXTS: u8 = 3;
const SEC_CHANGESET: u8 = 4;
const SEC_PACKAGES: u8 = 5;
const SEC_FUNCTIONS: u8 = 6;
const SEC_FILE_METRICS: u8 = 7;
const SEC_FUNCTION_METRICS: u8 = 8;
const SEC_COMPLEXITY_METRICS: u8 = 9;
const SEC_IMPORTS: u8 = 10;
const SEC_RESOLVED_IMPORTS: u8 = 11;
const SEC_MODULE_NODES: u8 = 12;
const SEC_MODULE_EDGES: u8 = 13;
const SEC_STABLE_KEYS: u8 = 14;
const SEC_SYMBOLS: u8 = 15;
const SEC_DEFINITIONS: u8 = 16;
const SEC_REFERENCES: u8 = 17;
const SEC_BRANCHES: u8 = 18;
const SEC_TESTS: u8 = 19;
const SEC_GO_TYPES: u8 = 20;
const SEC_TS_COMPONENTS: u8 = 21;
const SEC_TS_CLASSES: u8 = 22;
const SEC_STRING_LITERALS: u8 = 23;
const SEC_JSX_ATTRIBUTES: u8 = 24;
const SEC_COVERAGE: u8 = 25;
const SEC_CALL_GRAPH: u8 = 26;
const SEC_GO_SEM_FUNCTIONS: u8 = 27;
const SEC_GO_SEM_PARAMS: u8 = 28;
const SEC_GO_SEM_FIELDS: u8 = 29;
const SEC_GO_SEM_INSTANTIATIONS: u8 = 30;
const SEC_GO_SEM_METHOD_SETS: u8 = 31;
const SEC_GO_SEM_IMPLEMENTS: u8 = 32;
const SEC_GO_SEM_ROUTES: u8 = 33;
const SEC_GO_SEM_ROUTE_SERVES: u8 = 34;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum HostExecutionMode {
    Embedded,
    ThinSdk,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum HostRuleEntry {
    Rule {
        meta: RuleMeta,
        capabilities: Capabilities,
        fact_views: Vec<FactViewRequirement>,
    },
    MetaPanic,
    CapabilitiesPanic {
        meta: RuleMeta,
        fact_views: Vec<FactViewRequirement>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HostInfo {
    pub(crate) magic: String,
    pub(crate) protocol_version: u32,
    pub(crate) sdk_version: String,
    pub(crate) mode: HostExecutionMode,
    pub(crate) entries: Vec<HostRuleEntry>,
}

impl HostInfo {
    pub(crate) fn collect(rules: &[Rule], mode: HostExecutionMode) -> Self {
        let mut entries = Vec::with_capacity(rules.len());
        for rule in rules {
            let meta = match catch_unwind(AssertUnwindSafe(|| rule.meta())) {
                Ok(meta) => meta,
                Err(_) => {
                    entries.push(HostRuleEntry::MetaPanic);
                    continue;
                }
            };
            let fact_views = rule.fact_views().to_vec();
            match catch_unwind(AssertUnwindSafe(|| rule.capabilities())) {
                Ok(capabilities) => entries.push(HostRuleEntry::Rule {
                    meta,
                    capabilities,
                    fact_views,
                }),
                Err(_) => entries.push(HostRuleEntry::CapabilitiesPanic { meta, fact_views }),
            }
        }
        Self {
            magic: HOST_INFO_MAGIC.to_string(),
            protocol_version: SNAPSHOT_PROTOCOL_VERSION,
            sdk_version: env!("CARGO_PKG_VERSION").to_string(),
            mode,
            entries,
        }
    }
}

/// Lossless wire representation of [`toml::Value`] so thin-SDK rule hosts can
/// decode [`RuleOptions::settings`] without compiling `toml`'s parser or writer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum WireTomlValue {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Datetime(toml::value::Datetime),
    Array(Vec<WireTomlValue>),
    Table(BTreeMap<String, WireTomlValue>),
}

impl WireTomlValue {
    #[cfg(feature = "engine")]
    fn from_toml(value: &toml::Value) -> Self {
        match value {
            toml::Value::String(s) => Self::String(s.clone()),
            toml::Value::Integer(n) => Self::Integer(*n),
            toml::Value::Float(f) => Self::Float(*f),
            toml::Value::Boolean(b) => Self::Boolean(*b),
            toml::Value::Datetime(dt) => Self::Datetime(*dt),
            toml::Value::Array(items) => Self::Array(items.iter().map(Self::from_toml).collect()),
            toml::Value::Table(map) => Self::Table(
                map.iter()
                    .map(|(key, val)| (key.clone(), Self::from_toml(val)))
                    .collect(),
            ),
        }
    }

    #[cfg(not(feature = "engine"))]
    fn into_toml(self) -> toml::Value {
        match self {
            Self::String(s) => toml::Value::String(s),
            Self::Integer(n) => toml::Value::Integer(n),
            Self::Float(f) => toml::Value::Float(f),
            Self::Boolean(b) => toml::Value::Boolean(b),
            Self::Datetime(dt) => toml::Value::Datetime(dt),
            Self::Array(items) => {
                toml::Value::Array(items.into_iter().map(Self::into_toml).collect())
            }
            Self::Table(map) => toml::Value::Table(
                map.into_iter()
                    .map(|(key, val)| (key, val.into_toml()))
                    .collect(),
            ),
        }
    }
}

/// Serializable representation of [`RuleOptions`], preserving `toml::Value`
/// settings losslessly (including TOML datetimes).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct WireRuleOptions {
    pub(crate) severity: Option<Severity>,
    pub(crate) files: Vec<String>,
    pub(crate) allow_files: Vec<String>,
    pub(crate) allow: Vec<String>,
    pub(crate) max: Option<u32>,
    pub(crate) deny: Vec<String>,
    pub(crate) forbidden_imports: BTreeMap<String, Vec<String>>,
    pub(crate) settings: BTreeMap<String, WireTomlValue>,
}

impl WireRuleOptions {
    #[cfg(feature = "engine")]
    pub(crate) fn from_options(options: &RuleOptions) -> Result<Self> {
        let settings = options
            .settings
            .iter()
            .map(|(key, value)| (key.clone(), WireTomlValue::from_toml(value)))
            .collect();
        Ok(Self {
            severity: options.severity,
            files: options.files.clone(),
            allow_files: options.allow_files.clone(),
            allow: options.allow.clone(),
            max: options.max,
            deny: options.deny.clone(),
            forbidden_imports: options.forbidden_imports.clone(),
            settings,
        })
    }

    #[cfg(not(feature = "engine"))]
    pub(crate) fn into_options(self) -> Result<RuleOptions> {
        let settings = self
            .settings
            .into_iter()
            .map(|(key, value)| (key, value.into_toml()))
            .collect();
        Ok(RuleOptions {
            severity: self.severity,
            files: self.files,
            allow_files: self.allow_files,
            allow: self.allow,
            max: self.max,
            deny: self.deny,
            forbidden_imports: self.forbidden_imports,
            settings,
        })
    }
}

/// File paths cross the wire as their platform bytes on Unix, where a file
/// name need not be UTF-8, and as text elsewhere. A path that cannot be
/// represented fails the snapshot instead of being altered.
mod wire_path {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::path::{Path, PathBuf};

    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    pub(super) fn serialize<P: AsRef<Path>, S: Serializer>(
        path: &P,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            path.as_ref().as_os_str().as_bytes().serialize(serializer)
        }
        #[cfg(not(unix))]
        {
            path.as_ref()
                .to_str()
                .ok_or_else(|| serde::ser::Error::custom("path is not valid Unicode"))?
                .serialize(serializer)
        }
    }

    #[cfg_attr(feature = "engine", allow(dead_code))]
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            Ok(PathBuf::from(std::ffi::OsString::from_vec(
                Vec::<u8>::deserialize(deserializer)?,
            )))
        }
        #[cfg(not(unix))]
        {
            Ok(PathBuf::from(String::deserialize(deserializer)?))
        }
    }
}

#[cfg(feature = "engine")]
#[derive(Serialize)]
struct SnapshotFileMetaRef<'a> {
    id: FileId,
    #[serde(serialize_with = "wire_path::serialize")]
    path: &'a Path,
    relative_path: &'a str,
    language: Language,
    content_hash: &'a str,
    source_len: u64,
}

#[cfg(not(feature = "engine"))]
#[derive(Debug, Deserialize)]
struct SnapshotFileMeta {
    id: FileId,
    #[serde(deserialize_with = "wire_path::deserialize")]
    path: PathBuf,
    relative_path: String,
    language: Language,
    content_hash: String,
    source_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SnapshotCallEdge {
    pub(crate) caller: FunctionId,
    pub(crate) function: Option<FunctionId>,
    pub(crate) symbol: Option<SymbolId>,
    pub(crate) label: String,
    pub(crate) file: FileId,
    pub(crate) span: Span,
    pub(crate) precision: CallEdgePrecision,
    pub(crate) algorithm: CallEdgeAlgorithm,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SnapshotHeader {
    pub(crate) jobs_threads: usize,
    pub(crate) parallel: bool,
    pub(crate) kind: RuleKind,
    pub(crate) exact_enabled: BTreeSet<String>,
    pub(crate) options: BTreeMap<String, WireRuleOptions>,
    pub(crate) capability_support: CapabilitySupportView,
    pub(crate) completeness: CompletenessView,
    pub(crate) runtime_blocked_rules: BTreeSet<String>,
    pub(crate) unavailable_capabilities: BTreeSet<String>,
    pub(crate) timings_nanos: Option<BTreeMap<String, u64>>,
    pub(crate) go_semantic_route_budget_steps: Option<u64>,
    pub(crate) has_source_text: bool,
}

#[cfg(not(feature = "engine"))]
#[derive(Default)]
pub(crate) struct SnapshotData {
    pub(crate) files: Vec<SourceFile>,
    pub(crate) path_contexts: Option<PathContextIndex>,
    pub(crate) changeset: Option<ReviewChangeset>,
    pub(crate) packages: Vec<PackageFact>,
    pub(crate) functions: Vec<FunctionFact>,
    pub(crate) file_metrics: Vec<FileMetricFact>,
    pub(crate) function_metrics: Vec<FunctionMetricFact>,
    pub(crate) complexity_metrics: Vec<ComplexityMetricFact>,
    pub(crate) imports: Vec<ImportFact>,
    pub(crate) resolved_imports: Vec<ResolvedImportFact>,
    pub(crate) module_nodes: Vec<ModuleNode>,
    pub(crate) module_edges: Vec<ModuleEdge>,
    pub(crate) stable_keys: Vec<String>,
    pub(crate) symbols: Vec<SymbolFact>,
    pub(crate) definitions: Vec<DefinitionFact>,
    pub(crate) references: Vec<ReferenceFact>,
    pub(crate) branches: Vec<BranchObligation>,
    pub(crate) tests: Vec<TestFact>,
    pub(crate) go_types: Vec<GoTypeDeclFact>,
    pub(crate) ts_components: Vec<TsComponentFact>,
    pub(crate) ts_classes: Vec<TsClassFact>,
    pub(crate) string_literals: Vec<StringLiteralFact>,
    pub(crate) jsx_attributes: Vec<JsxAttributeFact>,
    pub(crate) coverage: Vec<CoverageFact>,
    pub(crate) call_graph_edges: Vec<SnapshotCallEdge>,
    pub(crate) go_semantic_functions: Vec<GoSemanticFunctionFact>,
    pub(crate) go_semantic_params: Vec<GoSemanticParamFact>,
    pub(crate) go_semantic_fields: Vec<GoSemanticFieldFact>,
    pub(crate) go_semantic_instantiations: Vec<GoSemanticInstantiationFact>,
    pub(crate) go_semantic_method_sets: Vec<GoSemanticMethodSetFact>,
    pub(crate) go_semantic_implements: Vec<GoSemanticImplementsFact>,
    pub(crate) go_semantic_routes: Vec<GoSemanticRouteFact>,
    pub(crate) go_semantic_route_serves: Vec<GoSemanticRouteServeFact>,
}

/// Writes a sectioned `PLSN` snapshot directly from borrowed `AnalysisDb`
/// slices, encoding non-empty fact sections in parallel and streaming raw
/// source text without cloning source strings.
#[cfg(feature = "engine")]
pub(crate) fn write_snapshot_to_writer<W: Write>(
    writer: &mut W,
    header: &SnapshotHeader,
    db: &crate::core::AnalysisDb,
    selection: SnapshotFactSelection,
) -> Result<()> {
    let header_bytes = crate::bin_codec::to_vec_with_capacity(header, 4096)
        .map_err(|error| anyhow::anyhow!("failed to encode snapshot header: {error}"))?;
    let header_len = u32::try_from(header_bytes.len())
        .map_err(|_| anyhow::anyhow!("snapshot header exceeds u32 length"))?;

    let mut active_sections: Vec<u8> = Vec::with_capacity(32);
    if !db.files().is_empty() {
        active_sections.push(SEC_FILES_META);
    }
    if db.path_contexts.is_some() {
        active_sections.push(SEC_PATH_CONTEXTS);
    }
    if selection.changeset && db.changeset().is_some() {
        active_sections.push(SEC_CHANGESET);
    }
    if selection.packages && !db.packages().is_empty() {
        active_sections.push(SEC_PACKAGES);
    }
    if selection.functions && !db.functions().is_empty() {
        active_sections.push(SEC_FUNCTIONS);
    }
    if selection.file_metrics && !db.file_metrics().is_empty() {
        active_sections.push(SEC_FILE_METRICS);
    }
    if selection.function_metrics && !db.function_metrics().is_empty() {
        active_sections.push(SEC_FUNCTION_METRICS);
    }
    if selection.complexity_metrics && !db.complexity_metrics().is_empty() {
        active_sections.push(SEC_COMPLEXITY_METRICS);
    }
    if selection.imports && !db.imports().is_empty() {
        active_sections.push(SEC_IMPORTS);
    }
    if selection.resolved_imports && !db.resolved_imports().is_empty() {
        active_sections.push(SEC_RESOLVED_IMPORTS);
    }
    if selection.module_graph && !db.module_nodes().is_empty() {
        active_sections.push(SEC_MODULE_NODES);
    }
    if selection.module_graph && !db.module_edges().is_empty() {
        active_sections.push(SEC_MODULE_EDGES);
    }
    if selection.needs_stable_keys() && db.stable_key_interner().len() > 0 {
        active_sections.push(SEC_STABLE_KEYS);
    }
    if selection.symbols && !db.symbols().is_empty() {
        active_sections.push(SEC_SYMBOLS);
    }
    if selection.symbols && !db.definitions().is_empty() {
        active_sections.push(SEC_DEFINITIONS);
    }
    if selection.references && !db.references().is_empty() {
        active_sections.push(SEC_REFERENCES);
    }
    if selection.branches && !db.branches().is_empty() {
        active_sections.push(SEC_BRANCHES);
    }
    if selection.tests && !db.tests().is_empty() {
        active_sections.push(SEC_TESTS);
    }
    if selection.go_type_decls && !db.go_types().is_empty() {
        active_sections.push(SEC_GO_TYPES);
    }
    if selection.ts_components && !db.ts_components().is_empty() {
        active_sections.push(SEC_TS_COMPONENTS);
    }
    if selection.ts_classes && !db.ts_classes().is_empty() {
        active_sections.push(SEC_TS_CLASSES);
    }
    if selection.string_literals && !db.string_literals().is_empty() {
        active_sections.push(SEC_STRING_LITERALS);
    }
    if selection.jsx_attributes && !db.jsx_attributes().is_empty() {
        active_sections.push(SEC_JSX_ATTRIBUTES);
    }
    if selection.coverage && !db.coverage().is_empty() {
        active_sections.push(SEC_COVERAGE);
    }
    if selection.call_graph {
        active_sections.push(SEC_CALL_GRAPH);
    }
    if (selection.go_types || selection.routes) && !db.go_semantic_functions().is_empty() {
        active_sections.push(SEC_GO_SEM_FUNCTIONS);
    }
    if selection.go_types && !db.go_semantic_params().is_empty() {
        active_sections.push(SEC_GO_SEM_PARAMS);
    }
    if selection.go_types && !db.go_semantic_fields().is_empty() {
        active_sections.push(SEC_GO_SEM_FIELDS);
    }
    if selection.go_types && !db.go_semantic_instantiations().is_empty() {
        active_sections.push(SEC_GO_SEM_INSTANTIATIONS);
    }
    if selection.go_types && !db.go_semantic_method_sets().is_empty() {
        active_sections.push(SEC_GO_SEM_METHOD_SETS);
    }
    if selection.go_types && !db.go_semantic_implements().is_empty() {
        active_sections.push(SEC_GO_SEM_IMPLEMENTS);
    }
    if selection.routes && !db.go_semantic_routes().is_empty() {
        active_sections.push(SEC_GO_SEM_ROUTES);
    }
    if selection.routes && !db.go_semantic_route_serves().is_empty() {
        active_sections.push(SEC_GO_SEM_ROUTE_SERVES);
    }

    let encoded_sections: Vec<(u8, Vec<u8>)> = active_sections
        .into_par_iter()
        .map(|sec_id| encode_section(sec_id, db, selection.source_text))
        .collect::<Result<Vec<_>>>()?;

    let stream_source_blob = selection.source_text && !db.files().is_empty();
    let total_sections = encoded_sections.len() + usize::from(stream_source_blob);
    let total_sections_u32 = u32::try_from(total_sections)
        .map_err(|_| anyhow::anyhow!("snapshot section count overflow"))?;

    writer.write_all(&SNAPSHOT_FILE_MAGIC)?;
    writer.write_all(&SNAPSHOT_PROTOCOL_VERSION.to_le_bytes())?;
    writer.write_all(&header_len.to_le_bytes())?;
    writer.write_all(&header_bytes)?;
    writer.write_all(&total_sections_u32.to_le_bytes())?;

    for (sec_id, payload) in encoded_sections {
        writer.write_all(&[sec_id])?;
        writer.write_all(&(payload.len() as u64).to_le_bytes())?;
        writer.write_all(&payload)?;
    }

    if stream_source_blob {
        let total_source_bytes: u64 = db.files().iter().map(|file| file.source.len() as u64).sum();
        writer.write_all(&[SEC_SOURCE_BLOB])?;
        writer.write_all(&total_source_bytes.to_le_bytes())?;
        for file in db.files() {
            writer.write_all(file.source.as_bytes())?;
        }
    }

    writer.flush()?;
    Ok(())
}

#[cfg(feature = "engine")]
fn encode_section(
    sec_id: u8,
    db: &crate::core::AnalysisDb,
    include_source_text: bool,
) -> Result<(u8, Vec<u8>)> {
    use crate::bin_codec::{fast_to_vec_with_capacity, to_vec_with_capacity};
    let payload = match sec_id {
        SEC_FILES_META => {
            let meta: Vec<SnapshotFileMetaRef<'_>> = db
                .files()
                .iter()
                .map(|file| SnapshotFileMetaRef {
                    id: file.id,
                    path: file.path.as_path(),
                    relative_path: file.relative_path.as_str(),
                    language: file.language,
                    content_hash: file.content_hash.as_str(),
                    source_len: if include_source_text {
                        file.source.len() as u64
                    } else {
                        0
                    },
                })
                .collect();
            fast_to_vec_with_capacity(&meta, meta.len().saturating_mul(128))
        }
        SEC_PATH_CONTEXTS => {
            let ctx = db
                .path_contexts
                .as_ref()
                .expect("SEC_PATH_CONTEXTS scheduled only when Some");
            fast_to_vec_with_capacity(ctx, 4096)
        }
        SEC_CHANGESET => {
            let cs = db
                .changeset()
                .expect("SEC_CHANGESET scheduled only when Some");
            fast_to_vec_with_capacity(cs, 4096)
        }
        SEC_PACKAGES => fast_to_vec_with_capacity(db.packages(), db.packages().len() * 64),
        SEC_FUNCTIONS => fast_to_vec_with_capacity(db.functions(), db.functions().len() * 64),
        SEC_FILE_METRICS => {
            fast_to_vec_with_capacity(db.file_metrics(), db.file_metrics().len() * 24)
        }
        SEC_FUNCTION_METRICS => {
            fast_to_vec_with_capacity(db.function_metrics(), db.function_metrics().len() * 24)
        }
        SEC_COMPLEXITY_METRICS => {
            fast_to_vec_with_capacity(db.complexity_metrics(), db.complexity_metrics().len() * 24)
        }
        SEC_IMPORTS => fast_to_vec_with_capacity(db.imports(), db.imports().len() * 48),
        SEC_RESOLVED_IMPORTS => {
            to_vec_with_capacity(db.resolved_imports(), db.resolved_imports().len() * 48)
        }
        SEC_MODULE_NODES => {
            fast_to_vec_with_capacity(db.module_nodes(), db.module_nodes().len() * 64)
        }
        SEC_MODULE_EDGES => {
            fast_to_vec_with_capacity(db.module_edges(), db.module_edges().len() * 24)
        }
        SEC_STABLE_KEYS => {
            let keys = db.stable_key_interner().export_keys();
            fast_to_vec_with_capacity(&keys, keys.len() * 48)
        }
        SEC_SYMBOLS => fast_to_vec_with_capacity(db.symbols(), db.symbols().len() * 64),
        SEC_DEFINITIONS => fast_to_vec_with_capacity(db.definitions(), db.definitions().len() * 32),
        SEC_REFERENCES => fast_to_vec_with_capacity(db.references(), db.references().len() * 48),
        SEC_BRANCHES => fast_to_vec_with_capacity(db.branches(), db.branches().len() * 48),
        SEC_TESTS => fast_to_vec_with_capacity(db.tests(), db.tests().len() * 48),
        SEC_GO_TYPES => fast_to_vec_with_capacity(db.go_types(), db.go_types().len() * 64),
        SEC_TS_COMPONENTS => {
            fast_to_vec_with_capacity(db.ts_components(), db.ts_components().len() * 48)
        }
        SEC_TS_CLASSES => fast_to_vec_with_capacity(db.ts_classes(), db.ts_classes().len() * 48),
        SEC_STRING_LITERALS => {
            fast_to_vec_with_capacity(db.string_literals(), db.string_literals().len() * 40)
        }
        SEC_JSX_ATTRIBUTES => {
            fast_to_vec_with_capacity(db.jsx_attributes(), db.jsx_attributes().len() * 48)
        }
        SEC_COVERAGE => fast_to_vec_with_capacity(db.coverage(), db.coverage().len() * 32),
        SEC_CALL_GRAPH => {
            let edges = db.call_graph_index().to_snapshot_edges(db);
            fast_to_vec_with_capacity(&edges, edges.len() * 48)
        }
        SEC_GO_SEM_FUNCTIONS => fast_to_vec_with_capacity(
            db.go_semantic_functions(),
            db.go_semantic_functions().len() * 64,
        ),
        SEC_GO_SEM_PARAMS => {
            fast_to_vec_with_capacity(db.go_semantic_params(), db.go_semantic_params().len() * 48)
        }
        SEC_GO_SEM_FIELDS => {
            fast_to_vec_with_capacity(db.go_semantic_fields(), db.go_semantic_fields().len() * 48)
        }
        SEC_GO_SEM_INSTANTIATIONS => fast_to_vec_with_capacity(
            db.go_semantic_instantiations(),
            db.go_semantic_instantiations().len() * 48,
        ),
        SEC_GO_SEM_METHOD_SETS => fast_to_vec_with_capacity(
            db.go_semantic_method_sets(),
            db.go_semantic_method_sets().len() * 48,
        ),
        SEC_GO_SEM_IMPLEMENTS => fast_to_vec_with_capacity(
            db.go_semantic_implements(),
            db.go_semantic_implements().len() * 32,
        ),
        SEC_GO_SEM_ROUTES => {
            fast_to_vec_with_capacity(db.go_semantic_routes(), db.go_semantic_routes().len() * 64)
        }
        SEC_GO_SEM_ROUTE_SERVES => fast_to_vec_with_capacity(
            db.go_semantic_route_serves(),
            db.go_semantic_route_serves().len() * 48,
        ),
        other => bail!("unknown snapshot section id {other}"),
    }
    .map_err(|error| anyhow::anyhow!("failed to encode snapshot section {sec_id}: {error}"))?;
    Ok((sec_id, payload))
}

/// Decodes a sectioned `PLSN` snapshot in parallel. Invokes `on_header`
/// immediately after decoding the header so the caller can configure the
/// worker pool before parallel section decoding begins.
#[cfg(not(feature = "engine"))]
pub(crate) fn decode_snapshot_bytes<F: FnOnce(&SnapshotHeader)>(
    bytes: &[u8],
    on_header: F,
) -> Result<(SnapshotHeader, SnapshotData)> {
    if bytes.len() < 12 || bytes[..4] != SNAPSHOT_FILE_MAGIC {
        bail!("invalid snapshot file magic");
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != SNAPSHOT_PROTOCOL_VERSION {
        bail!(
            "snapshot protocol mismatch: rule host expects v{}, engine sent v{}",
            SNAPSHOT_PROTOCOL_VERSION,
            version
        );
    }
    let header_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let header_end = 12usize
        .checked_add(header_len)
        .filter(|&end| end <= bytes.len())
        .context("snapshot header truncated")?;
    let header: SnapshotHeader = crate::bin_codec::from_slice(&bytes[12..header_end])
        .map_err(|error| anyhow::anyhow!("failed to decode snapshot header: {error}"))?;

    on_header(&header);

    let count_end = header_end
        .checked_add(4)
        .filter(|&end| end <= bytes.len())
        .context("snapshot section count truncated")?;
    let section_count = u32::from_le_bytes([
        bytes[header_end],
        bytes[header_end + 1],
        bytes[header_end + 2],
        bytes[header_end + 3],
    ]) as usize;

    let mut pos = count_end;
    let mut files_meta_bytes: Option<&[u8]> = None;
    let mut source_blob_bytes: &[u8] = &[];
    let mut other_sections: Vec<(u8, &[u8])> = Vec::with_capacity(section_count);

    for _ in 0..section_count {
        let sec_hdr_end = pos
            .checked_add(9)
            .filter(|&end| end <= bytes.len())
            .context("snapshot section header truncated")?;
        let sec_id = bytes[pos];
        let payload_len = u64::from_le_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
            bytes[pos + 8],
        ]) as usize;
        let payload_end = sec_hdr_end
            .checked_add(payload_len)
            .filter(|&end| end <= bytes.len())
            .context("snapshot section payload truncated")?;
        let slice = &bytes[sec_hdr_end..payload_end];
        pos = payload_end;
        match sec_id {
            SEC_FILES_META => files_meta_bytes = Some(slice),
            SEC_SOURCE_BLOB => source_blob_bytes = slice,
            _ => other_sections.push((sec_id, slice)),
        }
    }

    if pos != bytes.len() {
        bail!("trailing bytes in snapshot file");
    }

    enum DecodedSection {
        PathContexts(PathContextIndex),
        Changeset(ReviewChangeset),
        Packages(Vec<PackageFact>),
        Functions(Vec<FunctionFact>),
        FileMetrics(Vec<FileMetricFact>),
        FunctionMetrics(Vec<FunctionMetricFact>),
        ComplexityMetrics(Vec<ComplexityMetricFact>),
        Imports(Vec<ImportFact>),
        ResolvedImports(Vec<ResolvedImportFact>),
        ModuleNodes(Vec<ModuleNode>),
        ModuleEdges(Vec<ModuleEdge>),
        StableKeys(Vec<String>),
        Symbols(Vec<SymbolFact>),
        Definitions(Vec<DefinitionFact>),
        References(Vec<ReferenceFact>),
        Branches(Vec<BranchObligation>),
        Tests(Vec<TestFact>),
        GoTypes(Vec<GoTypeDeclFact>),
        TsComponents(Vec<TsComponentFact>),
        TsClasses(Vec<TsClassFact>),
        StringLiterals(Vec<StringLiteralFact>),
        JsxAttributes(Vec<JsxAttributeFact>),
        Coverage(Vec<CoverageFact>),
        CallGraph(Vec<SnapshotCallEdge>),
        GoSemFunctions(Vec<GoSemanticFunctionFact>),
        GoSemParams(Vec<GoSemanticParamFact>),
        GoSemFields(Vec<GoSemanticFieldFact>),
        GoSemInstantiations(Vec<GoSemanticInstantiationFact>),
        GoSemMethodSets(Vec<GoSemanticMethodSetFact>),
        GoSemImplements(Vec<GoSemanticImplementsFact>),
        GoSemRoutes(Vec<GoSemanticRouteFact>),
        GoSemRouteServes(Vec<GoSemanticRouteServeFact>),
    }

    let (files_result, sections_result) = rayon::join(
        || hydrate_snapshot_files(files_meta_bytes, source_blob_bytes, header.has_source_text),
        || {
            other_sections
                .into_par_iter()
                .map(|(sec_id, slice)| -> Result<DecodedSection> {
                    use crate::bin_codec::{fast_from_slice, from_slice};
                    let decoded = match sec_id {
                        SEC_PATH_CONTEXTS => DecodedSection::PathContexts(fast_from_slice(slice)?),
                        SEC_CHANGESET => DecodedSection::Changeset(fast_from_slice(slice)?),
                        SEC_PACKAGES => DecodedSection::Packages(fast_from_slice(slice)?),
                        SEC_FUNCTIONS => DecodedSection::Functions(fast_from_slice(slice)?),
                        SEC_FILE_METRICS => DecodedSection::FileMetrics(fast_from_slice(slice)?),
                        SEC_FUNCTION_METRICS => {
                            DecodedSection::FunctionMetrics(fast_from_slice(slice)?)
                        }
                        SEC_COMPLEXITY_METRICS => {
                            DecodedSection::ComplexityMetrics(fast_from_slice(slice)?)
                        }
                        SEC_IMPORTS => DecodedSection::Imports(fast_from_slice(slice)?),
                        SEC_RESOLVED_IMPORTS => DecodedSection::ResolvedImports(from_slice(slice)?),
                        SEC_MODULE_NODES => DecodedSection::ModuleNodes(fast_from_slice(slice)?),
                        SEC_MODULE_EDGES => DecodedSection::ModuleEdges(fast_from_slice(slice)?),
                        SEC_STABLE_KEYS => DecodedSection::StableKeys(fast_from_slice(slice)?),
                        SEC_SYMBOLS => DecodedSection::Symbols(fast_from_slice(slice)?),
                        SEC_DEFINITIONS => DecodedSection::Definitions(fast_from_slice(slice)?),
                        SEC_REFERENCES => DecodedSection::References(fast_from_slice(slice)?),
                        SEC_BRANCHES => DecodedSection::Branches(fast_from_slice(slice)?),
                        SEC_TESTS => DecodedSection::Tests(fast_from_slice(slice)?),
                        SEC_GO_TYPES => DecodedSection::GoTypes(fast_from_slice(slice)?),
                        SEC_TS_COMPONENTS => DecodedSection::TsComponents(fast_from_slice(slice)?),
                        SEC_TS_CLASSES => DecodedSection::TsClasses(fast_from_slice(slice)?),
                        SEC_STRING_LITERALS => {
                            DecodedSection::StringLiterals(fast_from_slice(slice)?)
                        }
                        SEC_JSX_ATTRIBUTES => {
                            DecodedSection::JsxAttributes(fast_from_slice(slice)?)
                        }
                        SEC_COVERAGE => DecodedSection::Coverage(fast_from_slice(slice)?),
                        SEC_CALL_GRAPH => DecodedSection::CallGraph(fast_from_slice(slice)?),
                        SEC_GO_SEM_FUNCTIONS => {
                            DecodedSection::GoSemFunctions(fast_from_slice(slice)?)
                        }
                        SEC_GO_SEM_PARAMS => DecodedSection::GoSemParams(fast_from_slice(slice)?),
                        SEC_GO_SEM_FIELDS => DecodedSection::GoSemFields(fast_from_slice(slice)?),
                        SEC_GO_SEM_INSTANTIATIONS => {
                            DecodedSection::GoSemInstantiations(fast_from_slice(slice)?)
                        }
                        SEC_GO_SEM_METHOD_SETS => {
                            DecodedSection::GoSemMethodSets(fast_from_slice(slice)?)
                        }
                        SEC_GO_SEM_IMPLEMENTS => {
                            DecodedSection::GoSemImplements(fast_from_slice(slice)?)
                        }
                        SEC_GO_SEM_ROUTES => DecodedSection::GoSemRoutes(fast_from_slice(slice)?),
                        SEC_GO_SEM_ROUTE_SERVES => {
                            DecodedSection::GoSemRouteServes(fast_from_slice(slice)?)
                        }
                        other => bail!("unknown snapshot section id {other}"),
                    };
                    Ok(decoded)
                })
                .collect::<Result<Vec<_>>>()
        },
    );

    let mut data = SnapshotData {
        files: files_result?,
        ..SnapshotData::default()
    };
    for section in sections_result? {
        match section {
            DecodedSection::PathContexts(v) => data.path_contexts = Some(v),
            DecodedSection::Changeset(v) => data.changeset = Some(v),
            DecodedSection::Packages(v) => data.packages = v,
            DecodedSection::Functions(v) => data.functions = v,
            DecodedSection::FileMetrics(v) => data.file_metrics = v,
            DecodedSection::FunctionMetrics(v) => data.function_metrics = v,
            DecodedSection::ComplexityMetrics(v) => data.complexity_metrics = v,
            DecodedSection::Imports(v) => data.imports = v,
            DecodedSection::ResolvedImports(v) => data.resolved_imports = v,
            DecodedSection::ModuleNodes(v) => data.module_nodes = v,
            DecodedSection::ModuleEdges(v) => data.module_edges = v,
            DecodedSection::StableKeys(v) => data.stable_keys = v,
            DecodedSection::Symbols(v) => data.symbols = v,
            DecodedSection::Definitions(v) => data.definitions = v,
            DecodedSection::References(v) => data.references = v,
            DecodedSection::Branches(v) => data.branches = v,
            DecodedSection::Tests(v) => data.tests = v,
            DecodedSection::GoTypes(v) => data.go_types = v,
            DecodedSection::TsComponents(v) => data.ts_components = v,
            DecodedSection::TsClasses(v) => data.ts_classes = v,
            DecodedSection::StringLiterals(v) => data.string_literals = v,
            DecodedSection::JsxAttributes(v) => data.jsx_attributes = v,
            DecodedSection::Coverage(v) => data.coverage = v,
            DecodedSection::CallGraph(v) => data.call_graph_edges = v,
            DecodedSection::GoSemFunctions(v) => data.go_semantic_functions = v,
            DecodedSection::GoSemParams(v) => data.go_semantic_params = v,
            DecodedSection::GoSemFields(v) => data.go_semantic_fields = v,
            DecodedSection::GoSemInstantiations(v) => data.go_semantic_instantiations = v,
            DecodedSection::GoSemMethodSets(v) => data.go_semantic_method_sets = v,
            DecodedSection::GoSemImplements(v) => data.go_semantic_implements = v,
            DecodedSection::GoSemRoutes(v) => data.go_semantic_routes = v,
            DecodedSection::GoSemRouteServes(v) => data.go_semantic_route_serves = v,
        }
    }

    Ok((header, data))
}

#[cfg(not(feature = "engine"))]
fn hydrate_snapshot_files(
    files_meta_bytes: Option<&[u8]>,
    source_blob: &[u8],
    has_source_text: bool,
) -> Result<Vec<SourceFile>> {
    let Some(meta_bytes) = files_meta_bytes else {
        return Ok(Vec::new());
    };
    let metas: Vec<SnapshotFileMeta> = crate::bin_codec::fast_from_slice(meta_bytes)
        .map_err(|error| anyhow::anyhow!("failed to decode snapshot file metadata: {error}"))?;
    if !has_source_text {
        let empty: Arc<str> = Arc::from("");
        return Ok(metas
            .into_iter()
            .map(|meta| {
                SourceFile::new_thin(
                    meta.id,
                    meta.path,
                    meta.relative_path,
                    meta.language,
                    Arc::clone(&empty),
                    meta.content_hash,
                )
            })
            .collect());
    }

    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(metas.len());
    let mut offset = 0usize;
    for meta in &metas {
        let len = usize::try_from(meta.source_len).context("snapshot source length overflow")?;
        let end = offset
            .checked_add(len)
            .filter(|&end| end <= source_blob.len())
            .context("snapshot source blob truncated")?;
        ranges.push((offset, end));
        offset = end;
    }
    if offset != source_blob.len() {
        bail!("snapshot source blob length mismatch");
    }

    metas
        .into_par_iter()
        .zip(ranges.into_par_iter())
        .map(|(meta, (start, end))| {
            let text = std::str::from_utf8(&source_blob[start..end])
                .map_err(|error| anyhow::anyhow!("invalid UTF-8 in snapshot source: {error}"))?;
            Ok(SourceFile::new_thin(
                meta.id,
                meta.path,
                meta.relative_path,
                meta.language,
                Arc::from(text),
                meta.content_hash,
            ))
        })
        .collect()
}

/// Which fact families need to be materialized in a [`SnapshotRequest`] for a
/// specific set of enabled rules.
#[cfg(feature = "engine")]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SnapshotFactSelection {
    pub(crate) source_text: bool,
    pub(crate) packages: bool,
    pub(crate) functions: bool,
    pub(crate) file_metrics: bool,
    pub(crate) function_metrics: bool,
    pub(crate) complexity_metrics: bool,
    pub(crate) imports: bool,
    pub(crate) resolved_imports: bool,
    pub(crate) module_graph: bool,
    pub(crate) symbols: bool,
    pub(crate) references: bool,
    pub(crate) branches: bool,
    pub(crate) tests: bool,
    pub(crate) go_type_decls: bool,
    pub(crate) ts_components: bool,
    pub(crate) ts_classes: bool,
    pub(crate) string_literals: bool,
    pub(crate) jsx_attributes: bool,
    pub(crate) coverage: bool,
    pub(crate) changeset: bool,
    pub(crate) call_graph: bool,
    pub(crate) go_types: bool,
    pub(crate) routes: bool,
}

#[cfg(feature = "engine")]
impl SnapshotFactSelection {
    pub(crate) fn from_host_rules(
        entries: &[HostRuleEntry],
        exact_enabled: &BTreeSet<String>,
        blocked: &BTreeSet<String>,
    ) -> Self {
        let mut selection = Self::default();
        for entry in entries {
            let HostRuleEntry::Rule {
                meta,
                capabilities,
                fact_views,
            } = entry
            else {
                continue;
            };
            if !exact_enabled.contains(&meta.id) || blocked.contains(&meta.id) {
                continue;
            }
            if fact_views.is_empty() {
                if capabilities.syntax {
                    selection.source_text = true;
                    selection.packages = true;
                    selection.functions = true;
                    selection.go_type_decls = true;
                }
            } else {
                for view in fact_views {
                    match view.view_type.as_str() {
                        "SourceFiles" => selection.source_text = true,
                        "Packages" => selection.packages = true,
                        "Functions" => selection.functions = true,
                        "GoTypeDecls" => selection.go_type_decls = true,
                        _ => {}
                    }
                }
            }
            if capabilities.imports {
                selection.imports = true;
                // `Imports::edges()` exposes `&SourceFile`, which includes `.source`.
                selection.source_text = true;
            }
            if capabilities.resolved_imports {
                selection.resolved_imports = true;
                // `ResolvedImports::by_specifier()` joins against `db.imports()`.
                selection.imports = true;
            }
            if capabilities.module_graph {
                selection.module_graph = true;
                // `ModuleGraphFacts::nodes_for_package()` joins against `db.packages()`.
                selection.packages = true;
            }
            if capabilities.symbols {
                selection.symbols = true;
            }
            if capabilities.references {
                selection.symbols = true;
                selection.references = true;
            }
            if capabilities.branch_obligations {
                selection.branches = true;
            }
            if capabilities.go_tests {
                selection.tests = true;
            }
            if capabilities.file_metrics {
                selection.file_metrics = true;
            }
            if capabilities.function_metrics {
                selection.function_metrics = true;
            }
            if capabilities.complexity_metrics {
                selection.complexity_metrics = true;
            }
            if capabilities.ts_components {
                selection.ts_components = true;
            }
            if capabilities.ts_classes {
                selection.ts_classes = true;
            }
            if capabilities.string_literals {
                selection.string_literals = true;
            }
            if capabilities.jsx_attributes {
                selection.jsx_attributes = true;
            }
            if capabilities.coverage_facts {
                selection.coverage = true;
            }
            if capabilities.changeset {
                selection.changeset = true;
            }
            if capabilities.call_graph {
                selection.call_graph = true;
            }
            if capabilities.go_types {
                selection.go_types = true;
                // `GoTypesIndex` joins typed Go functions to syntax `Functions`.
                selection.functions = true;
            }
            if capabilities.routes {
                selection.routes = true;
                // `Routes` resolves handlers via `GoTypesIndex` (`functions` + `go_semantic_functions`).
                selection.functions = true;
            }
        }
        selection
    }

    pub(crate) fn needs_stable_keys(self) -> bool {
        self.symbols || self.references || self.go_types || self.routes
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum EngineQueryRequest {
    EventsMatching(EventPattern),
    CallsForbiddenReachable(ReachQuery),
    ControlFlowMissingGuard(GuardQuery),
    ControlFlowGuardOutcomes(GuardQuery),
    ControlFlowMissingCleanup(LifecycleQuery),
    DataFlowForbidden(FlowQuery),
    DataFlowFlows(FlowSpec),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum EngineQueryResponse {
    Violations {
        items: Vec<PolicyViolation>,
        observed_events: u64,
    },
    Outcomes {
        items: Vec<PolicyResult>,
        observed_events: u64,
    },
    Flows {
        answer: FlowAnswer,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RuleRunWireResponse {
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) observed_events: BTreeMap<String, u64>,
    pub(crate) timings_nanos: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum ChildMessage {
    Query(EngineQueryRequest),
    Done(RuleRunWireResponse),
}

pub(crate) fn timings_to_nanos(timings: &BTreeMap<String, Duration>) -> BTreeMap<String, u64> {
    timings
        .iter()
        .map(|(id, duration)| {
            let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
            (id.clone(), nanos)
        })
        .collect()
}

pub(crate) fn timings_from_nanos(timings: &BTreeMap<String, u64>) -> BTreeMap<String, Duration> {
    timings
        .iter()
        .map(|(id, nanos)| (id.clone(), Duration::from_nanos(*nanos)))
        .collect()
}

pub(crate) fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let payload = crate::bin_codec::to_vec(value)
        .map_err(|error| anyhow::anyhow!("snapshot protocol encode failed: {error}"))?;
    let len = u32::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("snapshot protocol frame exceeds u32 length"))?;
    writer
        .write_all(&FRAME_MAGIC)
        .context("failed to write snapshot frame magic")?;
    writer
        .write_all(&len.to_le_bytes())
        .context("failed to write snapshot frame length")?;
    writer
        .write_all(&payload)
        .context("failed to write snapshot frame payload")?;
    writer.flush().context("failed to flush snapshot frame")?;
    Ok(())
}

pub(crate) fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T> {
    let mut header = [0_u8; 8];
    reader
        .read_exact(&mut header)
        .context("failed to read snapshot frame header")?;
    if header[..4] != FRAME_MAGIC {
        bail!("invalid snapshot protocol frame magic");
    }
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > MAX_FRAME_BYTES {
        bail!("snapshot protocol frame length {len} exceeds limit {MAX_FRAME_BYTES}");
    }
    let mut payload = vec![0_u8; len];
    reader
        .read_exact(&mut payload)
        .context("failed to read snapshot frame payload")?;
    crate::bin_codec::from_slice(&payload)
        .map_err(|error| anyhow::anyhow!("snapshot protocol decode failed: {error}"))
}

#[cfg(not(feature = "engine"))]
type RpcTransport = (
    std::io::BufReader<Box<dyn Read + Send>>,
    std::io::BufWriter<std::io::Stdout>,
);

#[cfg(not(feature = "engine"))]
pub(crate) struct SnapshotRpcClient {
    transport: std::sync::Mutex<RpcTransport>,
}

#[cfg(all(unix, not(feature = "engine")))]
#[allow(unsafe_code)]
fn take_reply_input() -> Box<dyn Read + Send> {
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
    let Ok(replies) = std::io::stdin().as_fd().try_clone_to_owned() else {
        return Box::new(std::io::stdin());
    };
    // SAFETY: descriptor 0 is this process's standard input; its only other
    // user is `std::io::stdin()`, which this host does not read after the
    // replies moved to the private duplicate above. Closing it frees slot 0,
    // which the next `open` takes, as POSIX gives the lowest free descriptor.
    drop(unsafe { OwnedFd::from_raw_fd(0) });
    if let Ok(empty) = std::fs::File::open("/dev/null")
        && empty.as_raw_fd() == 0
    {
        let _ = empty.into_raw_fd();
    }
    Box::new(std::fs::File::from(replies))
}

#[cfg(all(not(unix), not(feature = "engine")))]
fn take_reply_input() -> Box<dyn Read + Send> {
    Box::new(std::io::stdin())
}

#[cfg(not(feature = "engine"))]
impl SnapshotRpcClient {
    /// The client over the pipes the engine started this host with. Replies
    /// arrive on standard input, so on Unix the pipe is moved to a private
    /// descriptor first and standard input becomes empty: a rule, or a process
    /// a rule starts, that reads standard input sees end of input instead of
    /// waiting on, or consuming, the engine's replies.
    pub(crate) fn stdio() -> Self {
        Self {
            transport: std::sync::Mutex::new((
                std::io::BufReader::new(take_reply_input()),
                std::io::BufWriter::new(std::io::stdout()),
            )),
        }
    }

    pub(crate) fn request(&self, request: EngineQueryRequest) -> Result<EngineQueryResponse> {
        let mut guard = self
            .transport
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (reader, writer) = &mut *guard;
        write_frame(writer, &ChildMessage::Query(request))?;
        read_frame(reader)
    }

    pub(crate) fn send_done(&self, response: RuleRunWireResponse) -> Result<()> {
        let mut guard = self
            .transport
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (_, writer) = &mut *guard;
        write_frame(writer, &ChildMessage::Done(response))
    }
}

#[cfg(test)]
mod wire_path_tests {
    use super::wire_path;
    use serde::{Deserialize, Serialize};
    use std::path::{Path, PathBuf};

    #[derive(Serialize)]
    struct Sent<'a> {
        #[serde(serialize_with = "wire_path::serialize")]
        path: &'a Path,
        after: u32,
    }

    #[derive(Deserialize)]
    struct Received {
        #[serde(deserialize_with = "wire_path::deserialize")]
        path: PathBuf,
        after: u32,
    }

    fn round_trip(path: &Path) -> PathBuf {
        let bytes = crate::bin_codec::fast_to_vec_with_capacity(&Sent { path, after: 7 }, 64)
            .expect("encode path");
        let received: Received = crate::bin_codec::fast_from_slice(&bytes).expect("decode path");
        assert_eq!(received.after, 7, "the field after the path stays aligned");
        received.path
    }

    #[test]
    fn unicode_paths_cross_the_wire_unchanged() {
        let path = Path::new("/repo/src/caf\u{e9}/\u{1f600}.ts");
        assert_eq!(round_trip(path), path);
    }

    /// A file name that is not UTF-8 is a valid Unix path; the snapshot carries
    /// it rather than failing the whole check.
    #[cfg(unix)]
    #[test]
    fn non_utf8_unix_paths_cross_the_wire_unchanged() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/repo/src/bad\xffname.js"));
        assert_eq!(round_trip(path), path);
    }
}
