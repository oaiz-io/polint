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

#[cfg(feature = "engine")]
use std::collections::HashSet;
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
#[cfg(feature = "engine")]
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
pub(crate) const SNAPSHOT_PROTOCOL_VERSION: u32 = 5;
/// Hidden `polint` subcommand a thin-SDK rule host asks before it delegates a
/// directly invoked `check`, so it never hands work to an engine that cannot
/// run it.
pub(crate) const ENGINE_INFO_SUBCOMMAND: &str = "__polint-engine-info";
pub(crate) const ENGINE_INFO_MAGIC: &str = "polint-engine-info-v1";
/// Hidden host subcommand that prints the host's environment, so the engine can
/// start the host with the environment `cargo run` gives it.
pub(crate) const HOST_ENV_SUBCOMMAND: &str = "__polint-host-env";
/// The engine a directly run thin-SDK host hands `check` and `inspect rule` to.
pub(crate) const ENGINE_BIN_ENV: &str = "POLINT_ENGINE_BIN";

/// Points a rule host this engine starts back at this engine: a thin host that
/// hands a command on (as `polint test` makes it, through `cargo run`) then
/// reaches the engine that started it, not whichever `polint` is on `PATH`.
#[cfg(feature = "engine")]
pub(crate) fn point_host_at_this_engine(command: &mut std::process::Command) {
    if let Ok(engine) = std::env::current_exe() {
        command.env(ENGINE_BIN_ENV, engine);
    }
}

/// The environment as `KEY=VALUE` entries, each ended by a NUL byte: platform
/// bytes on Unix, text elsewhere.
#[cfg_attr(feature = "engine", allow(dead_code))]
pub(crate) fn encode_host_environment(
    environment: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in environment {
        out.extend_from_slice(&os_bytes(&key));
        out.push(b'=');
        out.extend_from_slice(&os_bytes(&value));
        out.push(0);
    }
    out
}

/// Reads [`encode_host_environment`]'s output; `None` when it is malformed. A
/// key may start with `=` (Windows keeps per-drive directories that way), so
/// the separator is the first `=` after the key's first byte.
#[cfg(any(feature = "engine", test))]
pub(crate) fn decode_host_environment(
    bytes: &[u8],
) -> Option<Vec<(std::ffi::OsString, std::ffi::OsString)>> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let at = 1 + entry.get(1..)?.iter().position(|byte| *byte == b'=')?;
            Some((os_string(&entry[..at])?, os_string(&entry[at + 1..])?))
        })
        .collect()
}

#[cfg(unix)]
fn os_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    value.to_string_lossy().into_owned().into_bytes()
}

#[cfg(all(unix, any(feature = "engine", test)))]
fn os_string(bytes: &[u8]) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::OsStrExt;
    Some(std::ffi::OsStr::from_bytes(bytes).to_os_string())
}

#[cfg(all(not(unix), any(feature = "engine", test)))]
fn os_string(bytes: &[u8]) -> Option<std::ffi::OsString> {
    String::from_utf8(bytes.to_vec()).ok().map(Into::into)
}

/// What an engine binary reports about the snapshot protocol it speaks.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct EngineInfo {
    pub(crate) magic: String,
    pub(crate) protocol_version: u32,
    pub(crate) version: String,
}

impl EngineInfo {
    #[cfg(feature = "engine")]
    pub(crate) fn current() -> Self {
        Self {
            magic: ENGINE_INFO_MAGIC.to_string(),
            protocol_version: SNAPSHOT_PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// Whether this engine runs hosts built against this SDK's protocol.
    #[cfg(not(feature = "engine"))]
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
/// Written only when a correction changed the call graph.
const SEC_CALL_GRAPH_CORRECTIONS: u8 = 35;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(any(feature = "engine", test), derive(Deserialize))]
pub(crate) enum HostExecutionMode {
    Embedded,
    ThinSdk,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(any(feature = "engine", test), derive(Deserialize))]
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

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(any(feature = "engine", test), derive(Deserialize))]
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
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) enum WireTomlValue {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    /// Carried as its TOML text: `Datetime`'s own encoding is a private
    /// single-field struct, which the binary codec cannot frame.
    Datetime(
        #[serde(deserialize_with = "wire_datetime::deserialize")]
        #[cfg_attr(
            any(feature = "engine", test),
            serde(serialize_with = "wire_datetime::serialize")
        )]
        toml::value::Datetime,
    ),
    Array(Vec<WireTomlValue>),
    Table(BTreeMap<String, WireTomlValue>),
}

/// A TOML datetime as the text TOML writes it, which parses back to the same
/// value (offset, precision and the date- or time-only forms included).
mod wire_datetime {
    #[cfg(any(feature = "engine", test))]
    use serde::Serializer;
    use serde::{Deserialize, Deserializer, de::Error as _};

    #[cfg(any(feature = "engine", test))]
    pub(super) fn serialize<S: Serializer>(
        value: &toml::value::Datetime,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<toml::value::Datetime, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(D::Error::custom)
    }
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
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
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
    #[cfg(any(not(feature = "engine"), test))]
    use serde::{Deserialize, Deserializer};
    #[cfg(any(feature = "engine", test))]
    use serde::{Serialize, Serializer};
    #[cfg(any(feature = "engine", test))]
    use std::path::Path;
    #[cfg(any(not(feature = "engine"), test))]
    use std::path::PathBuf;

    #[cfg(any(feature = "engine", test))]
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

    #[cfg(any(not(feature = "engine"), test))]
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

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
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

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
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
    pub(crate) has_source_text: bool,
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
    pub(crate) call_graph_corrections: crate::core::view_index::CallGraphCorrections,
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
#[cfg(all(feature = "engine", test))]
pub(crate) fn write_snapshot_to_writer<W: Write>(
    writer: &mut W,
    header: &SnapshotHeader,
    db: &crate::core::AnalysisDb,
    selection: SnapshotFactSelection,
) -> Result<()> {
    let source_plan = selection.source_plan(db);
    write_snapshot_to_writer_with_plan(writer, header, db, selection, &source_plan)
}

/// Writes a sectioned `PLSN` snapshot using a precomputed [`SnapshotSourcePlan`]
/// so callers that also inspect the plan (for header flags and trace metrics)
/// compute it once.
#[cfg(feature = "engine")]
pub(crate) fn write_snapshot_to_writer_with_plan<W: Write>(
    writer: &mut W,
    header: &SnapshotHeader,
    db: &crate::core::AnalysisDb,
    selection: SnapshotFactSelection,
    source_plan: &SnapshotSourcePlan<'_>,
) -> Result<()> {
    let adjusted_header;
    let effective_header = if header.has_source_text == source_plan.has_source_text {
        header
    } else {
        adjusted_header = SnapshotHeader {
            has_source_text: source_plan.has_source_text,
            ..header.clone()
        };
        &adjusted_header
    };
    let header_bytes = crate::bin_codec::to_vec_with_capacity(effective_header, 4096)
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
    if selection.call_graph && !db.call_graph_corrections().is_empty() {
        active_sections.push(SEC_CALL_GRAPH_CORRECTIONS);
    }

    let encoded_sections: Vec<(u8, Vec<u8>)> = active_sections
        .into_par_iter()
        .map(|sec_id| encode_section(sec_id, db, source_plan))
        .collect::<Result<Vec<_>>>()?;

    let stream_source_blob = source_plan.stream_source_blob;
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
        writer.write_all(&[SEC_SOURCE_BLOB])?;
        writer.write_all(&source_plan.streamed_source_bytes.to_le_bytes())?;
        for file in db.files() {
            if source_plan.streams_file_text(file) {
                writer.write_all(file.source.as_bytes())?;
            }
        }
    }

    writer.flush()?;
    Ok(())
}

#[cfg(feature = "engine")]
fn encode_section(
    sec_id: u8,
    db: &crate::core::AnalysisDb,
    source_plan: &SnapshotSourcePlan<'_>,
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
                    source_len: if source_plan.streams_file_text(file) {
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
        SEC_CALL_GRAPH_CORRECTIONS => fast_to_vec_with_capacity(db.call_graph_corrections(), 4096),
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
/// worker budget before parallel section decoding begins.
#[cfg(not(feature = "engine"))]
pub(crate) fn decode_snapshot_bytes<F: FnOnce(&SnapshotHeader)>(
    bytes: &[u8],
    on_header: F,
) -> Result<(SnapshotHeader, SnapshotData)> {
    decode_snapshot_bytes_with_jobs(bytes, |header| {
        on_header(header);
        crate::jobs::resolved_job_count()
    })
}

#[cfg(not(feature = "engine"))]
pub(crate) fn decode_snapshot_bytes_with_jobs<F: FnOnce(&SnapshotHeader) -> usize>(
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

    let max_workers = on_header(&header).max(1);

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
    let mut source_blob_bytes: Option<&[u8]> = None;
    // Each section takes at least its 9-byte header, so the input bounds how
    // many a well-formed snapshot can hold; a corrupt count reserves no more.
    let mut other_sections: Vec<(u8, &[u8])> =
        Vec::with_capacity(section_count.min((bytes.len() - count_end) / 9));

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
            SEC_SOURCE_BLOB => source_blob_bytes = Some(slice),
            _ => other_sections.push((sec_id, slice)),
        }
    }

    if pos != bytes.len() {
        bail!("trailing bytes in snapshot file");
    }

    enum DecodeTask<'a> {
        FilesMeta(&'a [u8]),
        Section(u8, &'a [u8]),
    }

    impl DecodeTask<'_> {
        fn byte_len(&self) -> usize {
            match self {
                Self::FilesMeta(slice) | Self::Section(_, slice) => slice.len(),
            }
        }
    }

    enum DecodedTask {
        FilesMeta(Vec<SnapshotFileMeta>),
        Section(DecodedSection),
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
        CallGraphCorrections(crate::core::view_index::CallGraphCorrections),
        GoSemFunctions(Vec<GoSemanticFunctionFact>),
        GoSemParams(Vec<GoSemanticParamFact>),
        GoSemFields(Vec<GoSemanticFieldFact>),
        GoSemInstantiations(Vec<GoSemanticInstantiationFact>),
        GoSemMethodSets(Vec<GoSemanticMethodSetFact>),
        GoSemImplements(Vec<GoSemanticImplementsFact>),
        GoSemRoutes(Vec<GoSemanticRouteFact>),
        GoSemRouteServes(Vec<GoSemanticRouteServeFact>),
    }

    let mut tasks: Vec<DecodeTask<'_>> =
        Vec::with_capacity(usize::from(files_meta_bytes.is_some()) + other_sections.len());
    if let Some(meta_bytes) = files_meta_bytes {
        tasks.push(DecodeTask::FilesMeta(meta_bytes));
    }
    for (sec_id, slice) in other_sections {
        tasks.push(DecodeTask::Section(sec_id, slice));
    }

    // Schedule largest sections first while preserving indexed output slots so
    // heavy sections do not trail behind smaller ones and error order stays
    // deterministic.
    let mut dispatch_order: Vec<usize> = (0..tasks.len()).collect();
    if tasks.len() > 1 && max_workers > 1 {
        crate::internal_core::sort_by_dyn(&mut dispatch_order, |&left, &right| {
            tasks[right].byte_len().cmp(&tasks[left].byte_len())
        });
    }

    let decoded_tasks: Vec<Result<DecodedTask>> =
        crate::jobs::run_bounded_in_order(&dispatch_order, max_workers, |task_idx| {
            use crate::bin_codec::{fast_from_slice, from_slice};
            match tasks[task_idx] {
                DecodeTask::FilesMeta(meta_bytes) => {
                    let metas: Vec<SnapshotFileMeta> =
                        fast_from_slice(meta_bytes).map_err(|error| {
                            anyhow::anyhow!("failed to decode snapshot file metadata: {error}")
                        })?;
                    Ok(DecodedTask::FilesMeta(metas))
                }
                DecodeTask::Section(sec_id, slice) => {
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
                        SEC_CALL_GRAPH_CORRECTIONS => {
                            DecodedSection::CallGraphCorrections(fast_from_slice(slice)?)
                        }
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
                    Ok(DecodedTask::Section(decoded))
                }
            }
        });

    let mut decoded_iter = decoded_tasks.into_iter();
    let decoded_metas = if files_meta_bytes.is_some() {
        match decoded_iter.next() {
            Some(Ok(DecodedTask::FilesMeta(metas))) => Some(metas),
            Some(Err(error)) => return Err(error),
            Some(Ok(DecodedTask::Section(_))) | None => {
                bail!("snapshot file metadata slot missing")
            }
        }
    } else {
        None
    };

    let (files, has_source_text) = hydrate_snapshot_files(
        decoded_metas,
        source_blob_bytes,
        header.has_source_text,
        max_workers,
    )?;

    let mut data = SnapshotData {
        files,
        has_source_text,
        ..SnapshotData::default()
    };
    for result in decoded_iter {
        let DecodedTask::Section(section) = result? else {
            bail!("unexpected file metadata task in section slots");
        };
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
            DecodedSection::CallGraphCorrections(v) => data.call_graph_corrections = v,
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
fn hydrate_one_snapshot_file(
    meta: SnapshotFileMeta,
    (start, end): (usize, usize),
    source_blob: &[u8],
) -> Result<SourceFile> {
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
}

#[cfg(not(feature = "engine"))]
fn hydrate_placeholder_files(metas: Vec<SnapshotFileMeta>) -> Vec<SourceFile> {
    let empty: Arc<str> = Arc::from("");
    metas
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
        .collect()
}

#[cfg(not(feature = "engine"))]
fn hydrate_snapshot_files(
    metas: Option<Vec<SnapshotFileMeta>>,
    source_blob: Option<&[u8]>,
    has_source_text: bool,
    max_workers: usize,
) -> Result<(Vec<SourceFile>, bool)> {
    let Some(metas) = metas else {
        if has_source_text
            && let Some(blob) = source_blob
            && !blob.is_empty()
        {
            bail!("snapshot source blob length mismatch");
        }
        return Ok((Vec::new(), has_source_text));
    };
    if !has_source_text {
        return Ok((hydrate_placeholder_files(metas), false));
    }
    if metas.is_empty() {
        if let Some(blob) = source_blob
            && !blob.is_empty()
        {
            bail!("snapshot source blob length mismatch");
        }
        return Ok((Vec::new(), true));
    }
    let Some(source_blob) = source_blob else {
        if metas.iter().any(|meta| meta.source_len > 0) {
            bail!("snapshot source blob truncated");
        }
        // Source blob section was omitted even though file metadata is present:
        // keep placeholder entries for file-path lookup, but mark source text
        // unavailable so omitted text is never mistaken for an empty file.
        return Ok((hydrate_placeholder_files(metas), false));
    };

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

    const PARALLEL_HYDRATE_MIN_FILES: usize = 32;
    const PARALLEL_HYDRATE_MIN_BYTES: usize = 64 * 1024;
    if max_workers <= 1
        || metas.len() < PARALLEL_HYDRATE_MIN_FILES
        || source_blob.len() < PARALLEL_HYDRATE_MIN_BYTES
    {
        let files = metas
            .into_iter()
            .zip(ranges)
            .map(|(meta, range)| hydrate_one_snapshot_file(meta, range, source_blob))
            .collect::<Result<Vec<_>>>()?;
        return Ok((files, true));
    }

    const FILE_WEIGHT_OVERHEAD: usize = 256;
    let total_files = metas.len();
    let target_chunks = max_workers.saturating_mul(4).min(total_files).max(1);
    let total_weight: usize = ranges
        .iter()
        .map(|(start, end)| (end - start).saturating_add(FILE_WEIGHT_OVERHEAD))
        .sum();
    let weight_per_chunk = total_weight.div_ceil(target_chunks).max(1);

    struct HydrateChunk {
        metas: Vec<SnapshotFileMeta>,
        range_start: usize,
    }

    let mut chunks: Vec<std::sync::Mutex<Option<HydrateChunk>>> = Vec::with_capacity(target_chunks);
    let mut current_metas = Vec::new();
    let mut current_start = 0usize;
    let mut current_weight = 0usize;
    for (idx, meta) in metas.into_iter().enumerate() {
        let (start, end) = ranges[idx];
        let weight = (end - start).saturating_add(FILE_WEIGHT_OVERHEAD);
        if !current_metas.is_empty()
            && current_weight.saturating_add(weight) > weight_per_chunk
            && chunks.len() + 1 < target_chunks
        {
            chunks.push(std::sync::Mutex::new(Some(HydrateChunk {
                metas: std::mem::take(&mut current_metas),
                range_start: current_start,
            })));
            current_start = idx;
            current_weight = 0;
        }
        current_metas.push(meta);
        current_weight = current_weight.saturating_add(weight);
    }
    if !current_metas.is_empty() {
        chunks.push(std::sync::Mutex::new(Some(HydrateChunk {
            metas: current_metas,
            range_start: current_start,
        })));
    }

    let chunk_results: Vec<Result<Vec<SourceFile>>> =
        crate::jobs::run_bounded_indexed(chunks.len(), max_workers, |chunk_idx| {
            let Some(chunk) = chunks[chunk_idx]
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::with_capacity(chunk.metas.len());
            for (offset, meta) in chunk.metas.into_iter().enumerate() {
                out.push(hydrate_one_snapshot_file(
                    meta,
                    ranges[chunk.range_start + offset],
                    source_blob,
                )?);
            }
            Ok(out)
        });

    let mut files = Vec::with_capacity(total_files);
    for chunk in chunk_results {
        files.extend(chunk?);
    }
    Ok((files, true))
}

/// Which fact families need to be materialized in a [`SnapshotRequest`] for a
/// specific set of enabled rules.
#[cfg(feature = "engine")]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SnapshotFactSelection {
    pub(crate) source_text: bool,
    pub(crate) changed_source_text: bool,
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
enum SnapshotSourceMode<'a> {
    AllFiles,
    ChangedFilesOnlyText(HashSet<&'a str>),
    NoSourceText,
}

/// Resolved source-blob streaming plan for a snapshot.
///
/// `SEC_FILES_META` always stays dense by `FileId` across all `db.files()`
/// (which on genuinely changed-only runs already contains only eligible changed
/// files or is empty). This plan controls which files carry non-zero
/// `source_len` and have their bytes streamed into `SEC_SOURCE_BLOB` so
/// fallback and mixed `ChangedFiles` thin snapshots stream zero unrelated
/// source bytes while preserving `SnapshotHeader::has_source_text`.
#[cfg(feature = "engine")]
pub(crate) struct SnapshotSourcePlan<'a> {
    mode: SnapshotSourceMode<'a>,
    pub(crate) has_source_text: bool,
    pub(crate) stream_source_blob: bool,
    pub(crate) streamed_source_files: usize,
    pub(crate) streamed_source_bytes: u64,
}

#[cfg(feature = "engine")]
impl SnapshotSourcePlan<'_> {
    fn streams_file_text(&self, file: &crate::core::SourceFile) -> bool {
        match &self.mode {
            SnapshotSourceMode::AllFiles => true,
            SnapshotSourceMode::ChangedFilesOnlyText(changed) => {
                changed.contains(file.relative_path.as_str())
            }
            SnapshotSourceMode::NoSourceText => false,
        }
    }
}

#[cfg(feature = "engine")]
impl SnapshotFactSelection {
    pub(crate) fn from_host_rules(
        entries: &[HostRuleEntry],
        exact_enabled: &BTreeSet<String>,
        blocked: &BTreeSet<String>,
    ) -> Self {
        use crate::analysis_plan::{FactDemand, fact_demands_for_capabilities_and_views};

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
            for demand in fact_demands_for_capabilities_and_views(*capabilities, fact_views) {
                match demand {
                    FactDemand::SourceFiles => selection.source_text = true,
                    FactDemand::ChangedFiles => {
                        selection.changeset = true;
                        // `ChangedFiles::source()` and `ChangedFileRef::source()` only
                        // ever borrow non-deleted changeset paths, never unrelated
                        // workspace files.
                        selection.changed_source_text = true;
                    }
                    FactDemand::Packages => selection.packages = true,
                    FactDemand::GoTypeDecls => selection.go_type_decls = true,
                    FactDemand::GoTests => selection.tests = true,
                    FactDemand::BranchObligations => selection.branches = true,
                    FactDemand::TsComponents => selection.ts_components = true,
                    FactDemand::TsClasses => selection.ts_classes = true,
                    FactDemand::JsxAttributes => selection.jsx_attributes = true,
                    FactDemand::Functions => selection.functions = true,
                    FactDemand::Imports => {
                        selection.imports = true;
                        // `Imports::edges()` exposes `&SourceFile`, which includes `.source`.
                        selection.source_text = true;
                    }
                    FactDemand::StringLiterals => selection.string_literals = true,
                    FactDemand::CoarseSyntax => {
                        selection.source_text = true;
                        selection.packages = true;
                        selection.functions = true;
                        selection.go_type_decls = true;
                    }
                    FactDemand::FileMetrics => selection.file_metrics = true,
                    FactDemand::FunctionMetrics => selection.function_metrics = true,
                    FactDemand::ComplexityMetrics => selection.complexity_metrics = true,
                    FactDemand::ResolvedImports => {
                        selection.resolved_imports = true;
                        // `ResolvedImports::by_specifier()` joins against `db.imports()`.
                        selection.imports = true;
                    }
                    FactDemand::ModuleGraph => {
                        selection.module_graph = true;
                        // `ModuleGraphFacts::nodes_for_package()` joins against `db.packages()`.
                        selection.packages = true;
                    }
                    FactDemand::Symbols => selection.symbols = true,
                    FactDemand::References => {
                        selection.symbols = true;
                        selection.references = true;
                    }
                    FactDemand::CallGraph => selection.call_graph = true,
                    FactDemand::GoTypes => {
                        selection.go_types = true;
                        // `GoTypesIndex` joins typed Go functions to syntax `Functions`.
                        selection.functions = true;
                    }
                    FactDemand::Routes => {
                        selection.routes = true;
                        // `Routes` resolves handlers via `GoTypesIndex` (`functions` + `go_semantic_functions`).
                        selection.functions = true;
                    }
                    FactDemand::Events
                    | FactDemand::Calls
                    | FactDemand::ControlFlow
                    | FactDemand::DataFlow
                    | FactDemand::Evidence => {}
                }
            }
            if capabilities.coverage_facts {
                selection.coverage = true;
            }
        }
        selection
    }

    pub(crate) fn needs_stable_keys(self) -> bool {
        self.symbols || self.references || self.go_types || self.routes
    }

    pub(crate) fn source_plan<'a>(self, db: &'a crate::core::AnalysisDb) -> SnapshotSourcePlan<'a> {
        if self.source_text {
            let streamed_source_bytes =
                db.files().iter().map(|file| file.source.len() as u64).sum();
            let has_files = !db.files().is_empty();
            return SnapshotSourcePlan {
                mode: SnapshotSourceMode::AllFiles,
                has_source_text: true,
                stream_source_blob: has_files,
                streamed_source_files: db.files().len(),
                streamed_source_bytes,
            };
        }

        if self.changed_source_text {
            let changed_paths: HashSet<&'a str> = db
                .changeset()
                .map(|cs| {
                    cs.files
                        .iter()
                        .filter(|entry| entry.status != crate::core::ChangeStatus::Deleted)
                        .map(|entry| entry.path.as_str())
                        .collect()
                })
                .unwrap_or_default();
            let mut matched_files = 0usize;
            let mut matched_bytes = 0u64;
            if !changed_paths.is_empty() {
                for file in db.files() {
                    if changed_paths.contains(file.relative_path.as_str()) {
                        matched_files += 1;
                        matched_bytes += file.source.len() as u64;
                    }
                }
            }
            return SnapshotSourcePlan {
                mode: SnapshotSourceMode::ChangedFilesOnlyText(changed_paths),
                has_source_text: matched_files > 0,
                stream_source_blob: matched_files > 0,
                streamed_source_files: matched_files,
                streamed_source_bytes: matched_bytes,
            };
        }

        SnapshotSourcePlan {
            mode: SnapshotSourceMode::NoSourceText,
            has_source_text: false,
            stream_source_blob: false,
            streamed_source_files: 0,
            streamed_source_bytes: 0,
        }
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(any(not(feature = "engine"), test), derive(Serialize))]
#[cfg_attr(any(feature = "engine", test), derive(Deserialize))]
pub(crate) enum EngineQueryRequest {
    EventsMatching(EventPattern),
    CallsForbiddenReachable(ReachQuery),
    ControlFlowMissingGuard(GuardQuery),
    ControlFlowGuardOutcomes(GuardQuery),
    ControlFlowMissingCleanup(LifecycleQuery),
    DataFlowForbidden(FlowQuery),
    DataFlowFlows(FlowSpec),
}

#[derive(Debug, Clone)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
#[cfg_attr(any(not(feature = "engine"), test), derive(Deserialize))]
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

#[derive(Debug, Clone)]
#[cfg_attr(any(not(feature = "engine"), test), derive(Serialize))]
#[cfg_attr(any(feature = "engine", test), derive(Deserialize))]
pub(crate) struct RuleRunWireResponse {
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) observed_events: BTreeMap<String, u64>,
    pub(crate) timings_nanos: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
#[cfg_attr(any(not(feature = "engine"), test), derive(Serialize))]
#[cfg_attr(any(feature = "engine", test), derive(Deserialize))]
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
    // The reader's limit: a larger frame would only be written to be refused.
    if payload.len() > MAX_FRAME_BYTES {
        bail!(
            "snapshot protocol frame length {} exceeds limit {MAX_FRAME_BYTES}",
            payload.len()
        );
    }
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
    std::io::BufWriter<Box<dyn Write + Send>>,
);

#[cfg(not(feature = "engine"))]
pub(crate) struct SnapshotRpcClient {
    transport: std::sync::Mutex<RpcTransport>,
}

/// The engine's reply pipe, inherited under the number the engine passed, or
/// standard input when none was passed.
#[cfg(all(unix, not(feature = "engine")))]
#[allow(unsafe_code)]
fn reply_input(handle: Option<i64>) -> Result<Box<dyn Read + Send>> {
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    let Some(handle) = handle else {
        return Ok(Box::new(std::io::stdin()));
    };
    let fd = RawFd::try_from(handle)
        .ok()
        .filter(|&fd| fd > 2)
        .context("reply pipe is not an inherited descriptor")?;
    // SAFETY: the engine opened `fd` for this process and passed its number as
    // the sole owner; nothing else in the host wraps it.
    let inherited = unsafe { OwnedFd::from_raw_fd(fd) };
    Ok(Box::new(take_over_reply_pipe(inherited)?))
}

/// Keeps a close-on-exec copy of the inherited reply pipe and closes the
/// inherited descriptor, so processes a rule starts never hold the engine's
/// reply pipe open.
#[cfg(all(unix, not(feature = "engine")))]
fn take_over_reply_pipe(inherited: std::os::fd::OwnedFd) -> Result<std::fs::File> {
    let owned = inherited
        .try_clone()
        .context("failed to take over the engine's reply pipe")?;
    drop(inherited);
    Ok(std::fs::File::from(owned))
}

#[cfg(all(test, target_os = "linux", not(feature = "engine")))]
mod reply_pipe_tests {
    use super::take_over_reply_pipe;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};

    /// The descriptor the host reads replies on is close-on-exec, and it still
    /// carries what the engine writes.
    #[test]
    fn the_reply_pipe_is_taken_over_close_on_exec() {
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let mut replies = take_over_reply_pipe(OwnedFd::from(reader)).expect("take over");
        let flags = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", replies.as_raw_fd()))
            .expect("fdinfo");
        let flags = flags
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .map(|value| u32::from_str_radix(value.trim(), 8).expect("octal flags"))
            .expect("flags line");
        const O_CLOEXEC: u32 = 0o2_000_000;
        assert_ne!(flags & O_CLOEXEC, 0, "close-on-exec: {flags:o}");
        writer.write_all(b"reply").expect("write");
        drop(writer);
        let mut text = String::new();
        replies.read_to_string(&mut text).expect("read");
        assert_eq!(text, "reply");
    }
}

#[cfg(all(windows, not(feature = "engine")))]
#[allow(unsafe_code)]
fn reply_input(handle: Option<i64>) -> Result<Box<dyn Read + Send>> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    let Some(handle) = handle else {
        return Ok(Box::new(std::io::stdin()));
    };
    let raw = usize::try_from(handle)
        .ok()
        .filter(|&raw| raw != 0)
        .context("reply pipe is not an inherited handle")?;
    // SAFETY: the engine made this pipe handle inheritable for this process and
    // passed its value as the sole owner; nothing else in the host wraps it.
    let inherited = unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) };
    // Keep a non-inheritable copy and close the inherited one, so processes a
    // rule starts never hold the engine's reply pipe open.
    let owned = inherited
        .try_clone()
        .context("failed to take over the engine's reply pipe")?;
    drop(inherited);
    Ok(Box::new(std::fs::File::from(owned)))
}

#[cfg(all(not(unix), not(windows), not(feature = "engine")))]
fn reply_input(_handle: Option<i64>) -> Result<Box<dyn Read + Send>> {
    Ok(Box::new(std::io::stdin()))
}

#[cfg(not(feature = "engine"))]
impl SnapshotRpcClient {
    /// The client over the engine's reply pipe (`reply`, inherited) and this
    /// host's standard output.
    pub(crate) fn new(reply: Option<i64>) -> Result<Self> {
        Ok(Self::over(reply_input(reply)?, Box::new(std::io::stdout())))
    }

    /// The client over `replies`, read for the engine's answers, and
    /// `requests`, written with this host's queries.
    fn over(replies: Box<dyn Read + Send>, requests: Box<dyn Write + Send>) -> Self {
        Self {
            transport: std::sync::Mutex::new((
                std::io::BufReader::new(replies),
                std::io::BufWriter::new(requests),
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

/// A host's queries when the engine's replies break: each one is an error,
/// never a hang or an answer read from the wrong place.
#[cfg(all(test, not(feature = "engine")))]
mod rpc_client_tests {
    use super::{
        ChildMessage, EngineQueryRequest, EngineQueryResponse, FRAME_MAGIC, SnapshotRpcClient,
        read_frame, write_frame,
    };
    use crate::sdk::dataflow::{FlowAnswer, FlowSpec};
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    /// What the client wrote, kept after the client is gone.
    #[derive(Clone, Default)]
    struct Sent(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sent {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn client(replies: Vec<u8>) -> (SnapshotRpcClient, Sent) {
        let sent = Sent::default();
        let client =
            SnapshotRpcClient::over(Box::new(Cursor::new(replies)), Box::new(sent.clone()));
        (client, sent)
    }

    fn query() -> EngineQueryRequest {
        EngineQueryRequest::DataFlowFlows(FlowSpec::new())
    }

    fn frame(value: &impl serde::Serialize) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, value).expect("encode frame");
        bytes
    }

    #[test]
    fn a_reply_answers_the_query_the_host_sent() {
        let reply = EngineQueryResponse::Flows {
            answer: FlowAnswer::default(),
        };
        let (client, sent) = client(frame(&reply));
        let answer = client.request(query()).expect("answered");
        assert!(matches!(answer, EngineQueryResponse::Flows { .. }));
        let written = sent.0.lock().unwrap().clone();
        let message: ChildMessage = read_frame(&mut Cursor::new(written)).expect("query frame");
        assert!(matches!(
            message,
            ChildMessage::Query(EngineQueryRequest::DataFlowFlows(_))
        ));
    }

    #[test]
    fn a_closed_reply_pipe_fails_every_query() {
        let (client, _) = client(Vec::new());
        assert!(client.request(query()).is_err(), "the engine is gone");
        assert!(client.request(query()).is_err(), "and stays gone");
    }

    #[test]
    fn a_garbage_reply_fails_the_query() {
        let (client, _) = client(b"not a frame at all".to_vec());
        let error = client.request(query()).expect_err("garbage is refused");
        assert!(format!("{error:#}").contains("magic"), "{error:#}");
    }

    #[test]
    fn a_reply_cut_off_mid_frame_fails_the_query_and_the_next() {
        let reply = EngineQueryResponse::Flows {
            answer: FlowAnswer::default(),
        };
        let mut bytes = frame(&reply);
        bytes.truncate(bytes.len() - 1);
        let (client, _) = client(bytes);
        assert!(client.request(query()).is_err());
        assert!(client.request(query()).is_err());
    }

    #[test]
    fn a_framed_reply_that_is_no_response_fails_the_query() {
        let mut bytes = FRAME_MAGIC.to_vec();
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&[0xff, 0xff, 0xff]);
        let (client, _) = client(bytes);
        assert!(client.request(query()).is_err());
    }
}

#[cfg(test)]
mod wire_toml_tests {
    use super::WireTomlValue;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Serialize, Deserialize)]
    struct Framed {
        settings: WireTomlValue,
        after: u32,
    }

    /// A datetime setting crosses the wire unchanged, in every TOML form, and
    /// leaves what follows it in the frame where it was.
    #[test]
    fn datetime_settings_round_trip_and_keep_the_frame_aligned() {
        for text in [
            "2026-03-01T04:05:06Z",
            "2026-03-01T04:05:06.123+02:00",
            "2026-03-01T04:05:06",
            "2026-03-01",
            "04:05:06",
        ] {
            let datetime: toml::value::Datetime = text.parse().expect("datetime");
            let settings = WireTomlValue::Table(BTreeMap::from([
                ("a_when".to_string(), WireTomlValue::Datetime(datetime)),
                (
                    "z_after".to_string(),
                    WireTomlValue::String("kept".to_string()),
                ),
            ]));
            let bytes = crate::bin_codec::to_vec(&Framed { settings, after: 7 }).expect("encode");
            let decoded: Framed = crate::bin_codec::from_slice(&bytes).expect("decode");
            assert_eq!(decoded.after, 7, "{text}: the frame stays aligned");
            let WireTomlValue::Table(table) = decoded.settings else {
                panic!("{text}: not a table");
            };
            assert!(
                matches!(&table["a_when"], WireTomlValue::Datetime(value) if *value == datetime),
                "{text}: {:?}",
                table["a_when"]
            );
            assert!(matches!(&table["z_after"], WireTomlValue::String(value) if value == "kept"));
        }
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

#[cfg(test)]
mod frame_tests {
    use super::{FRAME_MAGIC, MAX_FRAME_BYTES, read_frame, write_frame};
    use std::io::{Cursor, Read};

    /// A reader that fails the test when asked for more bytes than its
    /// budget, so a decoder that allocates or reads a declared payload before
    /// checking its length is caught instead of hanging or exhausting memory.
    struct BudgetReader<'a> {
        bytes: &'a [u8],
        budget: usize,
    }

    impl Read for BudgetReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(
                buf.len() <= self.budget,
                "frame reader asked for {} bytes past an over-limit length",
                buf.len()
            );
            let n = buf.len().min(self.bytes.len());
            buf[..n].copy_from_slice(&self.bytes[..n]);
            self.bytes = &self.bytes[n..];
            Ok(n)
        }
    }

    fn frame_with_len(len: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = FRAME_MAGIC.to_vec();
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn encoded(value: &(String, Vec<u32>)) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, value).expect("write frame");
        bytes
    }

    #[test]
    fn frames_round_trip_back_to_back() {
        let first = ("first".to_string(), vec![1, 2, 3]);
        let second = (String::new(), Vec::new());
        let mut bytes = encoded(&first);
        bytes.extend(encoded(&second));

        let mut reader = Cursor::new(bytes);
        let read_first: (String, Vec<u32>) = read_frame(&mut reader).expect("first frame");
        let read_second: (String, Vec<u32>) = read_frame(&mut reader).expect("second frame");
        assert_eq!(read_first, first);
        assert_eq!(read_second, second);
        assert!(
            read_frame::<_, (String, Vec<u32>)>(&mut reader).is_err(),
            "end of input after the last frame is an error"
        );
    }

    #[test]
    fn written_frame_is_magic_then_little_endian_payload_length() {
        let bytes = encoded(&("x".to_string(), vec![7]));
        assert_eq!(bytes[..4], FRAME_MAGIC);
        let len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        assert_eq!(len, bytes.len() - 8);
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut bytes = encoded(&("x".to_string(), vec![7]));
        bytes[0] ^= 0xff;
        let error = read_frame::<_, (String, Vec<u32>)>(&mut Cursor::new(bytes))
            .expect_err("bad magic must fail");
        assert!(format!("{error:#}").contains("magic"), "{error:#}");
    }

    #[test]
    fn over_limit_length_is_rejected_before_reading_the_payload() {
        let over = u32::try_from(MAX_FRAME_BYTES + 1).expect("limit fits u32");
        let bytes = frame_with_len(over, b"tail");
        let mut reader = BudgetReader {
            bytes: &bytes,
            budget: 8,
        };
        let error = read_frame::<_, (String, Vec<u32>)>(&mut reader)
            .expect_err("over-limit frame must fail");
        assert!(format!("{error:#}").contains("exceeds limit"), "{error:#}");
        assert_eq!(reader.bytes, b"tail", "the payload is left unread");

        let max = frame_with_len(u32::MAX, &[]);
        let mut reader = BudgetReader {
            bytes: &max,
            budget: 8,
        };
        assert!(read_frame::<_, (String, Vec<u32>)>(&mut reader).is_err());
    }

    #[test]
    fn end_of_input_before_any_frame_is_an_error() {
        let error = read_frame::<_, (String, Vec<u32>)>(&mut Cursor::new(Vec::new()))
            .expect_err("empty input must fail");
        assert!(format!("{error:#}").contains("header"), "{error:#}");
    }

    #[test]
    fn truncated_header_is_an_error_at_every_length() {
        let bytes = encoded(&("x".to_string(), vec![7]));
        for cut in 1..8 {
            let error = read_frame::<_, (String, Vec<u32>)>(&mut Cursor::new(&bytes[..cut]))
                .expect_err("truncated header must fail");
            assert!(
                format!("{error:#}").contains("header"),
                "cut {cut}: {error:#}"
            );
        }
    }

    #[test]
    fn truncated_payload_is_an_error_at_every_length() {
        let bytes = encoded(&("payload".to_string(), vec![1, 2, 3, 4]));
        for cut in 8..bytes.len() {
            let error = read_frame::<_, (String, Vec<u32>)>(&mut Cursor::new(&bytes[..cut]))
                .expect_err("truncated payload must fail");
            assert!(
                format!("{error:#}").contains("payload"),
                "cut {cut}: {error:#}"
            );
        }
    }

    #[test]
    fn payload_that_does_not_decode_is_an_error() {
        let bytes = frame_with_len(3, &[0xff, 0xff, 0xff]);
        let error = read_frame::<_, (String, Vec<u32>)>(&mut Cursor::new(bytes))
            .expect_err("undecodable payload must fail");
        assert!(format!("{error:#}").contains("decode"), "{error:#}");
    }
}

/// Test-side model of the `PLSN` layout: magic, protocol version, length-
/// prefixed header, section count, then `(id: u8, len: u64, payload)` per
/// section, all little-endian. The engine build checks the encoder's output
/// against it and the SDK build feeds its output to the decoder, so both ends
/// are held to one layout although no build compiles both ends.
#[cfg(test)]
pub(crate) mod snapshot_layout {
    use super::{SNAPSHOT_FILE_MAGIC, SnapshotHeader, wire_path};
    use crate::core::{CapabilitySupportView, CompletenessView, FileId, Language, RuleKind};
    use serde::{Deserialize, Serialize};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct Layout {
        pub(crate) version: u32,
        pub(crate) header: Vec<u8>,
        pub(crate) sections: Vec<(u8, Vec<u8>)>,
    }

    /// The file-metadata section entry, mirroring the encoder's borrowed form
    /// and the decoder's owned form field for field.
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct FileMeta {
        pub(crate) id: FileId,
        #[serde(
            serialize_with = "wire_path::serialize",
            deserialize_with = "wire_path::deserialize"
        )]
        pub(crate) path: PathBuf,
        pub(crate) relative_path: String,
        pub(crate) language: Language,
        pub(crate) content_hash: String,
        pub(crate) source_len: u64,
    }

    pub(crate) fn header(has_source_text: bool) -> SnapshotHeader {
        SnapshotHeader {
            jobs_threads: 3,
            parallel: true,
            kind: RuleKind::Check,
            exact_enabled: BTreeSet::from(["local/a".to_string()]),
            options: BTreeMap::new(),
            capability_support: CapabilitySupportView::empty(),
            completeness: CompletenessView::unknown(),
            runtime_blocked_rules: BTreeSet::new(),
            unavailable_capabilities: BTreeSet::new(),
            timings_nanos: None,
            go_semantic_route_budget_steps: Some(11),
            has_source_text,
        }
    }

    pub(crate) fn build(layout: &Layout) -> Vec<u8> {
        let mut bytes = SNAPSHOT_FILE_MAGIC.to_vec();
        bytes.extend_from_slice(&layout.version.to_le_bytes());
        let header_len = u32::try_from(layout.header.len()).expect("header fits u32");
        bytes.extend_from_slice(&header_len.to_le_bytes());
        bytes.extend_from_slice(&layout.header);
        let count = u32::try_from(layout.sections.len()).expect("count fits u32");
        bytes.extend_from_slice(&count.to_le_bytes());
        for (id, payload) in &layout.sections {
            bytes.push(*id);
            bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
            bytes.extend_from_slice(payload);
        }
        bytes
    }

    /// Splits `bytes` into its layout, failing the test on any framing
    /// violation, including bytes left over after the last section.
    #[cfg(feature = "engine")]
    pub(crate) fn parse(bytes: &[u8]) -> Layout {
        fn take<'a>(bytes: &mut &'a [u8], n: usize, what: &str) -> &'a [u8] {
            assert!(bytes.len() >= n, "snapshot truncated in {what}");
            let (head, tail) = bytes.split_at(n);
            *bytes = tail;
            head
        }
        let mut rest = bytes;
        assert_eq!(take(&mut rest, 4, "magic"), SNAPSHOT_FILE_MAGIC);
        let version = u32::from_le_bytes(take(&mut rest, 4, "version").try_into().unwrap());
        let header_len =
            u32::from_le_bytes(take(&mut rest, 4, "header length").try_into().unwrap()) as usize;
        let header = take(&mut rest, header_len, "header").to_vec();
        let count =
            u32::from_le_bytes(take(&mut rest, 4, "section count").try_into().unwrap()) as usize;
        let mut sections = Vec::new();
        for _ in 0..count {
            let id = take(&mut rest, 1, "section id")[0];
            let len = u64::from_le_bytes(take(&mut rest, 8, "section length").try_into().unwrap());
            let len = usize::try_from(len).expect("section length fits usize");
            sections.push((id, take(&mut rest, len, "section payload").to_vec()));
        }
        assert!(
            rest.is_empty(),
            "{} trailing bytes after the last section",
            rest.len()
        );
        Layout {
            version,
            header,
            sections,
        }
    }
}

#[cfg(all(test, feature = "engine"))]
mod snapshot_encode_tests {
    use super::snapshot_layout::{self, FileMeta};
    use super::{
        SEC_CALL_GRAPH, SEC_FILES_META, SEC_IMPORTS, SEC_SOURCE_BLOB, SEC_SYMBOLS,
        SNAPSHOT_PROTOCOL_VERSION, SnapshotFactSelection, SnapshotHeader, write_snapshot_to_writer,
    };
    use crate::core::{AnalysisDb, ImportFact, ImportId, Language, Span};

    const SOURCES: [(&str, &str); 2] = [
        ("a.ts", "import x from 'x';\n"),
        ("dir/b.ts", "export const caf\u{e9} = 1;\n"),
    ];

    fn db() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        for (relative, source) in SOURCES {
            let file = db.add_file(
                format!("/repo/{relative}").into(),
                relative.to_string(),
                source.to_string(),
            );
            db.push_import(ImportFact::new(
                ImportId::from_raw(0),
                file,
                None,
                "x".to_string(),
                Span::point(file, 1, 1),
                Language::TypeScript,
            ));
        }
        db
    }

    fn encode(db: &AnalysisDb, selection: SnapshotFactSelection) -> Vec<u8> {
        let header = snapshot_layout::header(selection.source_text);
        let mut bytes = Vec::new();
        write_snapshot_to_writer(&mut bytes, &header, db, selection).expect("encode snapshot");
        bytes
    }

    fn selection(source_text: bool) -> SnapshotFactSelection {
        SnapshotFactSelection {
            source_text,
            imports: true,
            call_graph: true,
            ..SnapshotFactSelection::default()
        }
    }

    /// The bytes of a fixed snapshot: the header with a configured rule's
    /// options and settings, and the files, imports, call graph and source
    /// sections. A host built for one format misreads another without an error,
    /// so any change to these bytes is a new wire format: bump
    /// `SNAPSHOT_PROTOCOL_VERSION` and this pin together. Unix only: file
    /// paths cross the wire as bytes there and as text elsewhere.
    #[cfg(unix)]
    #[test]
    fn wire_format_is_pinned_to_the_protocol_version() {
        let mut options = crate::core::RuleOptions {
            max: Some(57),
            files: vec!["src/**".to_string()],
            ..crate::core::RuleOptions::default()
        };
        options
            .settings
            .insert("enforce".to_string(), toml::Value::Boolean(true));
        let mut header = snapshot_layout::header(true);
        header.options.insert(
            "local/a".to_string(),
            super::WireRuleOptions::from_options(&options).expect("wire options"),
        );
        let mut bytes = Vec::new();
        write_snapshot_to_writer(&mut bytes, &header, &db(), selection(true))
            .expect("encode snapshot");
        let digest = crate::bin_codec::fast_hash_128_hex(b"snapshot-wire-format", &bytes);
        assert_eq!(
            (SNAPSHOT_PROTOCOL_VERSION, digest.as_str()),
            (5, "8a2a9dc88d14019aa98e9a597667f8d4"),
            "the snapshot wire format changed; bump SNAPSHOT_PROTOCOL_VERSION and update this pin"
        );
    }

    #[test]
    fn encoded_snapshot_follows_the_sectioned_layout() {
        let db = db();
        let bytes = encode(&db, selection(true));
        let layout = snapshot_layout::parse(&bytes);

        assert_eq!(layout.version, SNAPSHOT_PROTOCOL_VERSION);
        assert_eq!(
            snapshot_layout::build(&layout),
            bytes,
            "the layout model reproduces the encoder's bytes exactly"
        );
        let header: SnapshotHeader =
            crate::bin_codec::from_slice(&layout.header).expect("header decodes");
        assert_eq!(header.jobs_threads, 3);
        assert!(header.has_source_text);
        assert_eq!(header.go_semantic_route_budget_steps, Some(11));

        let ids: Vec<u8> = layout.sections.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            ids,
            vec![SEC_FILES_META, SEC_IMPORTS, SEC_CALL_GRAPH, SEC_SOURCE_BLOB],
            "fact sections ascend by id, unselected families are absent, and the source blob comes last"
        );
    }

    #[test]
    fn source_blob_is_the_file_sources_in_file_order_with_matching_lengths() {
        let db = db();
        let layout = snapshot_layout::parse(&encode(&db, selection(true)));

        let metas: Vec<FileMeta> = crate::bin_codec::fast_from_slice(&layout.sections[0].1)
            .expect("file metadata decodes");
        assert_eq!(metas.len(), SOURCES.len());
        for (meta, (relative, source)) in metas.iter().zip(SOURCES) {
            assert_eq!(meta.relative_path, relative);
            assert_eq!(
                meta.path,
                std::path::Path::new(&format!("/repo/{relative}"))
            );
            assert_eq!(meta.source_len, source.len() as u64);
        }

        let (blob_id, blob) = layout.sections.last().expect("source blob section");
        assert_eq!(*blob_id, SEC_SOURCE_BLOB);
        let expected: String = SOURCES.iter().map(|(_, source)| *source).collect();
        assert_eq!(blob.as_slice(), expected.as_bytes());
    }

    #[test]
    fn without_source_text_there_is_no_blob_and_file_lengths_are_zero() {
        let db = db();
        let layout = snapshot_layout::parse(&encode(&db, selection(false)));

        assert!(
            layout
                .sections
                .iter()
                .all(|(id, _)| *id != SEC_SOURCE_BLOB && *id != SEC_SYMBOLS)
        );
        let metas: Vec<FileMeta> = crate::bin_codec::fast_from_slice(&layout.sections[0].1)
            .expect("file metadata decodes");
        assert!(metas.iter().all(|meta| meta.source_len == 0), "{metas:?}");
    }

    #[test]
    fn empty_database_writes_only_the_sections_it_must() {
        let db = AnalysisDb::new();
        let layout = snapshot_layout::parse(&encode(&db, selection(true)));
        let ids: Vec<u8> = layout.sections.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            ids,
            vec![SEC_CALL_GRAPH],
            "empty fact families and an empty source blob are omitted"
        );
    }

    #[test]
    fn encoding_is_deterministic_across_runs() {
        let db = db();
        let first = encode(&db, selection(true));
        for _ in 0..8 {
            assert_eq!(encode(&db, selection(true)), first);
        }
    }
}

#[cfg(test)]
mod wire_format_tests;

#[cfg(all(test, not(feature = "engine")))]
mod snapshot_decode_tests {
    use super::snapshot_layout::{self, FileMeta, Layout};
    use super::{
        SEC_FILES_META, SEC_SOURCE_BLOB, SEC_STABLE_KEYS, SNAPSHOT_PROTOCOL_VERSION,
        decode_snapshot_bytes,
    };
    use crate::core::{FileId, Language};
    use std::cell::Cell;

    const SOURCES: [(&str, &str); 2] = [("a.ts", "let a = 1;\n"), ("b.ts", "caf\u{e9}\n")];

    fn header_bytes(has_source_text: bool) -> Vec<u8> {
        crate::bin_codec::to_vec(&snapshot_layout::header(has_source_text)).expect("header")
    }

    fn files_meta(with_lengths: bool) -> Vec<u8> {
        let metas: Vec<FileMeta> = SOURCES
            .iter()
            .enumerate()
            .map(|(index, (relative, source))| FileMeta {
                id: FileId::from_raw(index as u32),
                path: format!("/repo/{relative}").into(),
                relative_path: (*relative).to_string(),
                language: Language::TypeScript,
                content_hash: format!("hash-{index}"),
                source_len: if with_lengths { source.len() as u64 } else { 0 },
            })
            .collect();
        crate::bin_codec::fast_to_vec_with_capacity(&metas, 256).expect("file metadata")
    }

    fn blob() -> Vec<u8> {
        SOURCES
            .iter()
            .flat_map(|(_, source)| source.bytes())
            .collect()
    }

    fn stable_keys() -> Vec<u8> {
        let keys = vec!["k0".to_string(), "k1".to_string()];
        crate::bin_codec::fast_to_vec_with_capacity(&keys, 64).expect("stable keys")
    }

    fn valid_layout() -> Layout {
        Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(true),
            sections: vec![
                (SEC_FILES_META, files_meta(true)),
                (SEC_STABLE_KEYS, stable_keys()),
                (SEC_SOURCE_BLOB, blob()),
            ],
        }
    }

    fn decode_error(bytes: &[u8]) -> String {
        match decode_snapshot_bytes(bytes, |_| {}) {
            Ok(_) => panic!("malformed snapshot decoded"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[test]
    fn well_formed_snapshot_decodes_files_sources_and_sections() {
        let headers_seen = Cell::new(0);
        let (header, data) = decode_snapshot_bytes(&snapshot_layout::build(&valid_layout()), |h| {
            assert_eq!(h.jobs_threads, 3);
            headers_seen.set(headers_seen.get() + 1);
        })
        .expect("decode");

        assert_eq!(headers_seen.get(), 1, "the header callback runs once");
        assert!(header.has_source_text);
        assert_eq!(data.stable_keys, vec!["k0", "k1"]);
        assert_eq!(data.files.len(), SOURCES.len());
        for (index, (file, (relative, source))) in data.files.iter().zip(SOURCES).enumerate() {
            assert_eq!(file.id, FileId::from_raw(index as u32));
            assert_eq!(file.relative_path, relative);
            assert_eq!(
                file.path,
                std::path::Path::new(&format!("/repo/{relative}"))
            );
            assert_eq!(&*file.source, source);
        }
    }

    #[test]
    fn sections_decode_in_any_order() {
        let mut layout = valid_layout();
        layout.sections.reverse();
        let (_, data) =
            decode_snapshot_bytes(&snapshot_layout::build(&layout), |_| {}).expect("decode");
        assert_eq!(data.files.len(), SOURCES.len());
        assert_eq!(&*data.files[1].source, SOURCES[1].1);
    }

    #[test]
    fn without_source_text_files_decode_with_empty_sources() {
        let layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(false),
            sections: vec![(SEC_FILES_META, files_meta(false))],
        };
        let (_, data) =
            decode_snapshot_bytes(&snapshot_layout::build(&layout), |_| {}).expect("decode");
        assert_eq!(data.files.len(), SOURCES.len());
        assert!(data.files.iter().all(|file| file.source.is_empty()));
    }

    #[test]
    fn bad_file_magic_is_rejected() {
        let mut bytes = snapshot_layout::build(&valid_layout());
        bytes[..4].copy_from_slice(b"PLB1");
        assert!(decode_error(&bytes).contains("magic"));
    }

    #[test]
    fn input_shorter_than_the_fixed_prefix_is_rejected_at_every_length() {
        let bytes = snapshot_layout::build(&valid_layout());
        for cut in 0..12 {
            let error = decode_error(&bytes[..cut]);
            assert!(error.contains("magic"), "cut {cut}: {error}");
        }
    }

    #[test]
    fn protocol_version_mismatch_is_rejected_before_the_header_is_read() {
        let mut layout = valid_layout();
        layout.version = SNAPSHOT_PROTOCOL_VERSION + 1;
        let called = Cell::new(false);
        let error = decode_snapshot_bytes(&snapshot_layout::build(&layout), |_| called.set(true))
            .err()
            .map(|error| format!("{error:#}"))
            .expect("version mismatch must fail");
        assert!(error.contains("protocol mismatch"), "{error}");
        assert!(!called.get());
    }

    #[test]
    fn every_truncation_is_an_error() {
        let bytes = snapshot_layout::build(&valid_layout());
        for cut in 12..bytes.len() {
            let result = decode_snapshot_bytes(&bytes[..cut], |_| {});
            assert!(
                result.is_err(),
                "snapshot cut at {cut} of {} decoded",
                bytes.len()
            );
        }
    }

    #[test]
    fn truncated_header_is_rejected_without_calling_back() {
        let bytes = snapshot_layout::build(&valid_layout());
        let header_len = header_bytes(true).len();
        let called = Cell::new(false);
        let result = decode_snapshot_bytes(&bytes[..12 + header_len - 1], |_| called.set(true));
        let error = format!("{:#}", result.err().expect("truncated header must fail"));
        assert!(error.contains("header truncated"), "{error}");
        assert!(!called.get());
    }

    #[test]
    fn missing_section_count_is_rejected() {
        let mut bytes = snapshot_layout::build(&Layout {
            sections: Vec::new(),
            ..valid_layout()
        });
        bytes.truncate(bytes.len() - 1);
        assert!(decode_error(&bytes).contains("section count truncated"));
    }

    #[test]
    fn truncated_section_header_is_rejected() {
        let mut bytes = snapshot_layout::build(&Layout {
            sections: vec![(SEC_STABLE_KEYS, stable_keys())],
            ..valid_layout()
        });
        let section_start = bytes.len() - stable_keys().len() - 9;
        bytes.truncate(section_start + 5);
        assert!(decode_error(&bytes).contains("section header truncated"));
    }

    /// A corrupt section count is an error, not a reservation the process
    /// cannot make.
    #[test]
    fn huge_section_count_without_sections_is_an_error() {
        let mut bytes = snapshot_layout::build(&Layout {
            sections: Vec::new(),
            ..valid_layout()
        });
        let count_at = bytes.len() - 4;
        bytes[count_at..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_error(&bytes).contains("section header truncated"));
    }

    #[test]
    fn section_length_past_the_end_is_rejected() {
        let mut layout = valid_layout();
        layout.sections.truncate(1);
        let mut bytes = snapshot_layout::build(&layout);
        let len_at = bytes.len() - layout.sections[0].1.len() - 8;
        for declared in [layout.sections[0].1.len() as u64 + 1, u64::MAX] {
            bytes[len_at..len_at + 8].copy_from_slice(&declared.to_le_bytes());
            let error = decode_error(&bytes);
            assert!(
                error.contains("payload truncated"),
                "len {declared}: {error}"
            );
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = snapshot_layout::build(&valid_layout());
        bytes.push(0);
        assert!(decode_error(&bytes).contains("trailing bytes"));
    }

    #[test]
    fn unknown_section_id_is_rejected() {
        let mut layout = valid_layout();
        layout.sections.push((200, Vec::new()));
        assert!(
            decode_error(&snapshot_layout::build(&layout)).contains("unknown snapshot section")
        );
    }

    #[test]
    fn source_blob_that_disagrees_with_file_lengths_is_rejected() {
        let mut short = valid_layout();
        short.sections[2].1.pop();
        assert!(decode_error(&snapshot_layout::build(&short)).contains("source blob truncated"));

        let mut long = valid_layout();
        long.sections[2].1.push(b'\n');
        assert!(decode_error(&snapshot_layout::build(&long)).contains("length mismatch"));
    }

    #[test]
    fn source_that_is_not_utf8_is_rejected() {
        let mut layout = valid_layout();
        layout.sections[2].1[0] = 0xff;
        assert!(decode_error(&snapshot_layout::build(&layout)).contains("UTF-8"));
    }

    #[test]
    fn undecodable_section_payload_is_rejected() {
        let mut layout = valid_layout();
        layout.sections[1].1 = vec![0xff; 3];
        assert!(decode_snapshot_bytes(&snapshot_layout::build(&layout), |_| {}).is_err());
    }

    #[test]
    fn parallel_hydration_and_sections_match_across_jobs_1_2_and_auto() {
        use super::{SEC_IMPORTS, SEC_PACKAGES, decode_snapshot_bytes_with_jobs};
        use crate::core::{ImportFact, ImportId, PackageFact, PackageId, Span};

        // 64 files totaling > 128 KiB to exercise multi-chunk parallel hydration.
        let file_count = 64usize;
        let mut metas = Vec::with_capacity(file_count);
        let mut blob_bytes = Vec::new();
        let mut expected_sources = Vec::with_capacity(file_count);
        let mut packages = Vec::with_capacity(file_count);
        let mut imports = Vec::with_capacity(file_count);

        for index in 0..file_count {
            let file = FileId::from_raw(index as u32);
            let relative = format!("src/mod_{index:03}.ts");
            let repeats = if index % 11 == 0 { 160 } else { 40 };
            let source = format!(
                "// file {index} caf\u{e9}\n{}",
                "const x = 1;\n".repeat(repeats)
            );
            blob_bytes.extend_from_slice(source.as_bytes());
            metas.push(FileMeta {
                id: file,
                path: format!("/repo/{relative}").into(),
                relative_path: relative,
                language: Language::TypeScript,
                content_hash: format!("h-{index}"),
                source_len: source.len() as u64,
            });
            expected_sources.push(source);
            packages.push(PackageFact::new(
                PackageId::from_raw(index as u64),
                file,
                format!("pkg_{index}"),
                Span::point(file, 1, 1),
                Language::TypeScript,
            ));
            imports.push(ImportFact::new(
                ImportId::from_raw(index as u64),
                file,
                None,
                format!("./dep_{index}"),
                Span::point(file, 1, 1),
                Language::TypeScript,
            ));
        }

        let layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(true),
            sections: vec![
                (
                    SEC_FILES_META,
                    crate::bin_codec::fast_to_vec_with_capacity(&metas, 4096).expect("metas"),
                ),
                (
                    SEC_PACKAGES,
                    crate::bin_codec::fast_to_vec_with_capacity(&packages, 4096).expect("packages"),
                ),
                (
                    SEC_IMPORTS,
                    crate::bin_codec::fast_to_vec_with_capacity(&imports, 4096).expect("imports"),
                ),
                (SEC_STABLE_KEYS, stable_keys()),
                (SEC_SOURCE_BLOB, blob_bytes),
            ],
        };
        let bytes = snapshot_layout::build(&layout);
        let auto_jobs = crate::jobs::resolve_job_count(
            crate::jobs::JobsSpec::Auto,
            crate::jobs::available_cpus(),
        );

        for _round in 0..4 {
            for jobs in [1usize, 2, 4, auto_jobs] {
                let (_, data) =
                    decode_snapshot_bytes_with_jobs(&bytes, |_| jobs).expect("decode snapshot");
                assert_eq!(data.files.len(), file_count);
                assert_eq!(data.packages.len(), file_count);
                assert_eq!(data.imports.len(), file_count);
                assert_eq!(data.stable_keys, vec!["k0", "k1"]);
                for (index, file) in data.files.iter().enumerate() {
                    assert_eq!(file.id, FileId::from_raw(index as u32));
                    assert_eq!(&*file.source, expected_sources[index]);
                }
            }
        }
    }

    #[test]
    fn parallel_hydration_rejects_invalid_utf8_in_later_chunk() {
        use super::decode_snapshot_bytes_with_jobs;

        let file_count = 48usize;
        let mut metas = Vec::with_capacity(file_count);
        let mut blob_bytes = Vec::new();
        for index in 0..file_count {
            let chunk = "a".repeat(2048);
            if index == file_count - 2 {
                blob_bytes.extend_from_slice(&[0xff; 2048]);
            } else {
                blob_bytes.extend_from_slice(chunk.as_bytes());
            }
            metas.push(FileMeta {
                id: FileId::from_raw(index as u32),
                path: format!("/repo/f{index}.ts").into(),
                relative_path: format!("f{index}.ts"),
                language: Language::TypeScript,
                content_hash: format!("h-{index}"),
                source_len: 2048,
            });
        }
        let layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(true),
            sections: vec![
                (
                    SEC_FILES_META,
                    crate::bin_codec::fast_to_vec_with_capacity(&metas, 2048).expect("metas"),
                ),
                (SEC_SOURCE_BLOB, blob_bytes),
            ],
        };
        let bytes = snapshot_layout::build(&layout);
        for jobs in [1usize, 2, 4] {
            let error = match decode_snapshot_bytes_with_jobs(&bytes, |_| jobs) {
                Ok(_) => panic!("invalid UTF-8 chunk must fail"),
                Err(error) => format!("{error:#}"),
            };
            assert!(error.contains("UTF-8"), "{error}");
        }
    }

    #[test]
    fn empty_snapshot_decodes_cleanly_across_job_counts() {
        use super::decode_snapshot_bytes_with_jobs;

        let layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(true),
            sections: Vec::new(),
        };
        let bytes = snapshot_layout::build(&layout);
        for jobs in [1usize, 2] {
            let (_, data) = decode_snapshot_bytes_with_jobs(&bytes, |_| jobs).expect("decode");
            assert!(data.files.is_empty());
            assert!(data.packages.is_empty());
        }
    }

    #[test]
    fn omitted_source_text_is_never_mistaken_for_empty_file_in_thin_db() {
        use super::SEC_CHANGESET;
        use crate::core::{AnalysisDb, ChangeStatus, ChangedFile, ReviewChangeset};
        use crate::sdk::facts::{ChangedFiles, FactView, SourceFiles};

        let changeset = ReviewChangeset {
            files: vec![
                ChangedFile {
                    path: "a.ts".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                ChangedFile {
                    path: "empty.ts".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![],
                },
            ],
        };
        let changeset_bytes =
            crate::bin_codec::fast_to_vec_with_capacity(&changeset, 256).expect("changeset");

        // Case 1: older engine omits source text (`has_source_text = false`).
        let omitted_layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(false),
            sections: vec![
                (SEC_FILES_META, files_meta(false)),
                (SEC_CHANGESET, changeset_bytes.clone()),
            ],
        };
        let (header, data) =
            decode_snapshot_bytes(&snapshot_layout::build(&omitted_layout), |_| {})
                .expect("decode omitted");
        assert!(!data.has_source_text);
        let db = AnalysisDb::from_snapshot_parts(&header, data, None);
        let changes = ChangedFiles::build(&db);
        assert_eq!(changes.source("a.ts"), None);
        for entry in changes.iter() {
            assert_eq!(entry.source(), None);
        }

        // Case 2: empty file with `has_source_text = true` and empty `SEC_SOURCE_BLOB` yields `Some("")`.
        let empty_meta = vec![FileMeta {
            id: FileId::from_raw(0),
            path: "/repo/empty.ts".into(),
            relative_path: "empty.ts".to_string(),
            language: Language::TypeScript,
            content_hash: "empty-hash".to_string(),
            source_len: 0,
        }];
        let empty_meta_bytes =
            crate::bin_codec::fast_to_vec_with_capacity(&empty_meta, 256).expect("empty meta");
        let present_empty_layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(true),
            sections: vec![
                (SEC_FILES_META, empty_meta_bytes.clone()),
                (SEC_CHANGESET, changeset_bytes.clone()),
                (SEC_SOURCE_BLOB, Vec::new()),
            ],
        };
        let (header, data) =
            decode_snapshot_bytes(&snapshot_layout::build(&present_empty_layout), |_| {})
                .expect("decode empty");
        assert!(data.has_source_text);
        let db = AnalysisDb::from_snapshot_parts(&header, data, None);
        let changes = ChangedFiles::build(&db);
        assert_eq!(changes.source("empty.ts"), Some(""));
        assert_eq!(
            SourceFiles::build(&db)
                .by_path("empty.ts")
                .map(|file| file.source.as_ref()),
            Some("")
        );

        // Case 3: `has_source_text = true` with zero lengths but omitted `SEC_SOURCE_BLOB`
        // must still report source text unavailable (`None`).
        let missing_blob_layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(true),
            sections: vec![
                (SEC_FILES_META, empty_meta_bytes),
                (SEC_CHANGESET, changeset_bytes),
            ],
        };
        let (header, data) =
            decode_snapshot_bytes(&snapshot_layout::build(&missing_blob_layout), |_| {})
                .expect("decode missing blob");
        assert!(!data.has_source_text);
        let db = AnalysisDb::from_snapshot_parts(&header, data, None);
        let changes = ChangedFiles::build(&db);
        assert_eq!(changes.source("empty.ts"), None);
    }

    #[test]
    fn changed_only_blob_with_dense_file_meta_resolves_all_file_ids_and_changed_sources() {
        use super::SEC_CHANGESET;
        use crate::core::{AnalysisDb, ChangeStatus, ChangedFile, ReviewChangeset};
        use crate::sdk::facts::{ChangedFiles, FactView};

        // Mirrors a mixed thin snapshot (e.g. ChangedFiles + DataFlow / Functions)
        // where SEC_FILES_META stays dense across all 3 files while unchanged
        // files carry `source_len = 0` and only the changed file's bytes are
        // present in SEC_SOURCE_BLOB.
        let changed_text = "package c_changed\n";
        let metas = vec![
            FileMeta {
                id: FileId::from_raw(0),
                path: "/repo/src/a.go".into(),
                relative_path: "src/a.go".to_string(),
                language: Language::Go,
                content_hash: "h-a".to_string(),
                source_len: 0,
            },
            FileMeta {
                id: FileId::from_raw(1),
                path: "/repo/src/b.go".into(),
                relative_path: "src/b.go".to_string(),
                language: Language::Go,
                content_hash: "h-b".to_string(),
                source_len: 0,
            },
            FileMeta {
                id: FileId::from_raw(2),
                path: "/repo/src/c.go".into(),
                relative_path: "src/c.go".to_string(),
                language: Language::Go,
                content_hash: "h-c".to_string(),
                source_len: changed_text.len() as u64,
            },
        ];
        let changeset = ReviewChangeset {
            files: vec![ChangedFile {
                path: "src/c.go".to_string(),
                status: ChangeStatus::Modified,
                new_line_ranges: vec![(1, 1)],
            }],
        };
        let layout = Layout {
            version: SNAPSHOT_PROTOCOL_VERSION,
            header: header_bytes(true),
            sections: vec![
                (
                    SEC_FILES_META,
                    crate::bin_codec::fast_to_vec_with_capacity(&metas, 256).expect("metas"),
                ),
                (
                    SEC_CHANGESET,
                    crate::bin_codec::fast_to_vec_with_capacity(&changeset, 256)
                        .expect("changeset"),
                ),
                (SEC_SOURCE_BLOB, changed_text.as_bytes().to_vec()),
            ],
        };
        let (header, data) =
            decode_snapshot_bytes(&snapshot_layout::build(&layout), |_| {}).expect("decode");
        assert!(data.has_source_text);
        let db = AnalysisDb::from_snapshot_parts(&header, data, None);
        assert_eq!(db.path_for(FileId::from_raw(0)), "src/a.go");
        assert_eq!(db.path_for(FileId::from_raw(1)), "src/b.go");
        assert_eq!(db.path_for(FileId::from_raw(2)), "src/c.go");
        let changes = ChangedFiles::build(&db);
        assert_eq!(changes.source("src/c.go"), Some(changed_text));
        assert_eq!(changes.source("src/a.go"), None);
        assert_eq!(changes.source("src/b.go"), None);
    }
}

#[cfg(test)]
mod host_environment_tests {
    use super::{decode_host_environment, encode_host_environment};
    use std::ffi::OsString;

    #[test]
    fn the_host_environment_round_trips_including_windows_drive_keys() {
        let environment = vec![
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("EMPTY"), OsString::new()),
            (OsString::from("=C:"), OsString::from("C:\\repo")),
            (OsString::from("WITH_EQUALS"), OsString::from("a=b=c")),
        ];
        let bytes = encode_host_environment(environment.clone().into_iter());
        assert_eq!(decode_host_environment(&bytes), Some(environment));
        assert_eq!(decode_host_environment(b"NO_SEPARATOR\0"), None);
    }

    #[cfg(feature = "engine")]
    #[test]
    fn snapshot_fact_selection_routes_exact_views_and_conservative_fallbacks() {
        use super::{HostRuleEntry, SnapshotFactSelection};
        use crate::core::{Capabilities, RuleKind, RuleMeta};
        use crate::diagnostics::Severity;
        use crate::rule_manifest::FactViewRequirement;
        use std::collections::BTreeSet;

        let select = |id: &str, capabilities: Capabilities, views: &[(&str, &str)]| {
            let entry = HostRuleEntry::Rule {
                meta: RuleMeta {
                    id: id.to_string(),
                    description: id.to_string(),
                    severity: Severity::Warn,
                    kind: RuleKind::Check,
                },
                capabilities,
                fact_views: views
                    .iter()
                    .map(|(view_type, capability)| FactViewRequirement {
                        view_type: (*view_type).to_string(),
                        canonical_path: format!("polint::sdk::facts::{view_type}<'_>"),
                        capability: (*capability).to_string(),
                        parameter_name: "view".to_string(),
                    })
                    .collect(),
            };
            let enabled = BTreeSet::from([id.to_string()]);
            let blocked = BTreeSet::new();
            SnapshotFactSelection::from_host_rules(&[entry], &enabled, &blocked)
        };

        let source_only = select(
            "local/source",
            Capabilities::new().syntax(),
            &[("SourceFiles", "syntax")],
        );
        assert!(source_only.source_text);
        assert!(!source_only.packages);
        assert!(!source_only.functions);
        assert!(!source_only.go_type_decls);
        assert!(!source_only.imports);

        let changed_only = select(
            "local/review",
            Capabilities::new().changeset(),
            &[("ChangedFiles", "changeset")],
        );
        assert!(changed_only.changeset);
        assert!(!changed_only.source_text);
        assert!(changed_only.changed_source_text);
        assert!(!changed_only.packages);
        assert!(!changed_only.functions);

        let go_type_decls = select(
            "local/go-decls",
            Capabilities::new().syntax(),
            &[("GoTypeDecls", "syntax")],
        );
        assert!(go_type_decls.go_type_decls);
        assert!(!go_type_decls.source_text);
        assert!(!go_type_decls.packages);
        assert!(!go_type_decls.functions);

        let imports_only = select(
            "local/imports",
            Capabilities::new().imports(),
            &[("Imports", "imports")],
        );
        assert!(imports_only.imports);
        assert!(imports_only.source_text);
        assert!(!imports_only.functions);

        let resolved = select(
            "local/resolved",
            Capabilities::new().resolved_imports(),
            &[("ResolvedImports", "resolved_imports")],
        );
        assert!(resolved.resolved_imports);
        assert!(resolved.imports);

        let module_graph = select(
            "local/modules",
            Capabilities::new().module_graph(),
            &[("ModuleGraphFacts", "module_graph")],
        );
        assert!(module_graph.module_graph);
        assert!(module_graph.packages);

        let refs = select(
            "local/refs",
            Capabilities::new().references(),
            &[("References", "references")],
        );
        assert!(refs.references);
        assert!(refs.symbols);

        let go_types = select(
            "local/go-types",
            Capabilities::new().go_types(),
            &[("GoTypes", "go_types")],
        );
        assert!(go_types.go_types);
        assert!(go_types.functions);

        let routes = select(
            "local/routes",
            Capabilities::new().routes(),
            &[("Routes", "routes")],
        );
        assert!(routes.routes);
        assert!(routes.functions);

        let legacy = select("local/legacy", Capabilities::new().syntax(), &[]);
        assert!(legacy.source_text);
        assert!(legacy.packages);
        assert!(legacy.functions);
        assert!(legacy.go_type_decls);

        let unknown_view = select(
            "local/unknown",
            Capabilities::new().syntax(),
            &[("UnrecognizedView", "syntax")],
        );
        assert!(unknown_view.source_text);
        assert!(unknown_view.packages);
        assert!(unknown_view.functions);
        assert!(unknown_view.go_type_decls);
    }

    #[cfg(feature = "engine")]
    #[test]
    fn changed_source_selection_streams_zero_unrelated_bytes_across_fallback_and_mixed_packs() {
        use super::{
            SEC_CHANGESET, SEC_FILES_META, SEC_FUNCTIONS, SEC_SOURCE_BLOB, SnapshotFactSelection,
            SnapshotHeader, snapshot_layout, write_snapshot_to_writer_with_plan,
        };
        use crate::core::{AnalysisDb, ChangeStatus, ChangedFile, FileId, ReviewChangeset};
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct FileMeta {
            id: FileId,
            #[allow(dead_code)]
            #[serde(deserialize_with = "super::wire_path::deserialize")]
            path: std::path::PathBuf,
            relative_path: String,
            #[allow(dead_code)]
            language: crate::core::Language,
            #[allow(dead_code)]
            content_hash: String,
            source_len: u64,
        }

        let assert_dense_file_ids = |metas: &[FileMeta]| {
            for (index, meta) in metas.iter().enumerate() {
                assert_eq!(
                    meta.id,
                    FileId::from_raw(index as u32),
                    "SEC_FILES_META must remain dense by FileId"
                );
            }
        };

        let encode = |db: &AnalysisDb, selection: SnapshotFactSelection| {
            let plan = selection.source_plan(db);
            let header = snapshot_layout::header(plan.has_source_text);
            let mut bytes = Vec::new();
            write_snapshot_to_writer_with_plan(&mut bytes, &header, db, selection, &plan)
                .expect("encode snapshot");
            let layout = snapshot_layout::parse(&bytes);
            let decoded_header: SnapshotHeader =
                crate::bin_codec::from_slice(&layout.header).expect("header");
            (
                plan.streamed_source_files,
                plan.streamed_source_bytes,
                decoded_header,
                layout,
            )
        };

        let make_db = |changeset: Option<ReviewChangeset>| {
            let mut db = AnalysisDb::new();
            db.add_file(
                "/repo/src/a_unchanged.go".into(),
                "src/a_unchanged.go".to_string(),
                "package big\n".repeat(4096),
            );
            db.add_file(
                "/repo/src/b_empty.ts".into(),
                "src/b_empty.ts".to_string(),
                String::new(),
            );
            db.add_file(
                "/repo/src/c_changed.go".into(),
                "src/c_changed.go".to_string(),
                "package changed\n".to_string(),
            );
            if let Some(cs) = changeset {
                db.set_changeset(cs);
            }
            db
        };

        let changed_only_sel = SnapshotFactSelection {
            changeset: true,
            changed_source_text: true,
            ..SnapshotFactSelection::default()
        };
        let mixed_functions_sel = SnapshotFactSelection {
            changeset: true,
            changed_source_text: true,
            functions: true,
            ..SnapshotFactSelection::default()
        };

        // 1. Pure ChangedFiles (and RPC policy combinations like ChangedFiles+DataFlow
        //    which share this selection) on a full DB: keeps dense FileId metadata
        //    for all 3 files with `source_len = 0` on unchanged files, and streams
        //    zero bytes of `src/a_unchanged.go`.
        let cs = ReviewChangeset {
            files: vec![
                ChangedFile {
                    path: "src/b_empty.ts".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: Vec::new(),
                },
                ChangedFile {
                    path: "src/c_changed.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                ChangedFile {
                    path: "src/deleted.go".to_string(),
                    status: ChangeStatus::Deleted,
                    new_line_ranges: Vec::new(),
                },
            ],
        };
        let db = make_db(Some(cs));
        let (streamed_files, streamed_bytes, header, layout) = encode(&db, changed_only_sel);
        assert!(header.has_source_text);
        assert_eq!(streamed_files, 2);
        assert_eq!(streamed_bytes, "package changed\n".len() as u64);
        let ids: Vec<u8> = layout.sections.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![SEC_FILES_META, SEC_CHANGESET, SEC_SOURCE_BLOB]);
        let metas: Vec<FileMeta> =
            crate::bin_codec::fast_from_slice(&layout.sections[0].1).expect("metas");
        assert_dense_file_ids(&metas);
        let meta_paths: Vec<(&str, u64)> = metas
            .iter()
            .map(|m| (m.relative_path.as_str(), m.source_len))
            .collect();
        assert_eq!(
            meta_paths,
            vec![
                ("src/a_unchanged.go", 0),
                ("src/b_empty.ts", 0),
                ("src/c_changed.go", "package changed\n".len() as u64),
            ]
        );
        assert_eq!(layout.sections[2].1.as_slice(), b"package changed\n");

        // 2. Pure ChangedFiles with `None` changeset (`polint check`) or empty/deleted-only diff:
        //    dense SEC_FILES_META with `source_len = 0`, zero SEC_SOURCE_BLOB, `has_source_text = false`.
        for empty_db in [
            make_db(None),
            make_db(Some(ReviewChangeset::default())),
            make_db(Some(ReviewChangeset {
                files: vec![ChangedFile {
                    path: "src/deleted.go".to_string(),
                    status: ChangeStatus::Deleted,
                    new_line_ranges: Vec::new(),
                }],
            })),
        ] {
            let (streamed_files, streamed_bytes, header, layout) =
                encode(&empty_db, changed_only_sel);
            assert!(!header.has_source_text);
            assert_eq!(streamed_files, 0);
            assert_eq!(streamed_bytes, 0);
            assert!(layout.sections.iter().all(|(id, _)| *id != SEC_SOURCE_BLOB));
            let metas: Vec<FileMeta> =
                crate::bin_codec::fast_from_slice(&layout.sections[0].1).expect("metas");
            assert_dense_file_ids(&metas);
            assert_eq!(metas.len(), 3);
            assert!(metas.iter().all(|m| m.source_len == 0));
        }

        // 3. Pure ChangedFiles where the ONLY matching changed file is empty `""`:
        //    emits dense SEC_FILES_META + 0-byte SEC_SOURCE_BLOB + `has_source_text = true`.
        let empty_file_db = make_db(Some(ReviewChangeset {
            files: vec![ChangedFile {
                path: "src/b_empty.ts".to_string(),
                status: ChangeStatus::Added,
                new_line_ranges: Vec::new(),
            }],
        }));
        let (streamed_files, streamed_bytes, header, layout) =
            encode(&empty_file_db, changed_only_sel);
        assert!(header.has_source_text);
        assert_eq!(streamed_files, 1);
        assert_eq!(streamed_bytes, 0);
        let ids: Vec<u8> = layout.sections.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![SEC_FILES_META, SEC_CHANGESET, SEC_SOURCE_BLOB]);
        let metas: Vec<FileMeta> =
            crate::bin_codec::fast_from_slice(&layout.sections[0].1).expect("metas");
        assert_dense_file_ids(&metas);
        assert!(layout.sections[2].1.is_empty());

        // 4. Mixed `ChangedFiles` + `Functions`: keeps dense SEC_FILES_META for all 3
        //    files, sets `source_len = 0` on unchanged files, and streams ONLY changed bytes.
        let (streamed_files, streamed_bytes, header, layout) = encode(&db, mixed_functions_sel);
        assert!(header.has_source_text);
        assert_eq!(streamed_files, 2);
        assert_eq!(streamed_bytes, "package changed\n".len() as u64);
        assert!(layout.sections.iter().all(|(id, _)| *id != SEC_FUNCTIONS));
        let metas: Vec<FileMeta> =
            crate::bin_codec::fast_from_slice(&layout.sections[0].1).expect("metas");
        assert_dense_file_ids(&metas);
        let meta_paths: Vec<(&str, u64)> = metas
            .iter()
            .map(|m| (m.relative_path.as_str(), m.source_len))
            .collect();
        assert_eq!(
            meta_paths,
            vec![
                ("src/a_unchanged.go", 0),
                ("src/b_empty.ts", 0),
                ("src/c_changed.go", "package changed\n".len() as u64),
            ]
        );
        let blob = layout
            .sections
            .iter()
            .find(|(id, _)| *id == SEC_SOURCE_BLOB)
            .map(|(_, bytes)| bytes.as_slice());
        assert_eq!(blob, Some(b"package changed\n".as_slice()));

        // 5. Mixed `ChangedFiles` + `Functions` with `None` changeset (`polint check`):
        //    keeps dense SEC_FILES_META with `source_len = 0`, omits SEC_SOURCE_BLOB,
        //    and sets `has_source_text = false`.
        let check_db = make_db(None);
        let (streamed_files, streamed_bytes, header, layout) =
            encode(&check_db, mixed_functions_sel);
        assert!(!header.has_source_text);
        assert_eq!(streamed_files, 0);
        assert_eq!(streamed_bytes, 0);
        assert!(layout.sections.iter().all(|(id, _)| *id != SEC_SOURCE_BLOB));
        let metas: Vec<FileMeta> =
            crate::bin_codec::fast_from_slice(&layout.sections[0].1).expect("metas");
        assert_dense_file_ids(&metas);
        assert_eq!(metas.len(), 3);
        assert!(metas.iter().all(|m| m.source_len == 0));
    }
}
