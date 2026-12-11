#[cfg(all(test, feature = "engine"))]
use crate::analysis::data_flow::facts::{
    DataFlowConfidence, DataFlowModelFact, DataFlowNodeFact, DataFlowPrecision, DataFlowStatus,
    DataFlowValidation,
};
#[cfg(all(test, feature = "engine"))]
use crate::analysis::evidence::facts::{EvidenceNodeFact, EvidencePrecision};

#[cfg(all(test, feature = "engine"))]
use crate::analysis::data_flow::store::DataFlowOutput;
#[cfg(all(test, feature = "engine"))]
use crate::analysis::extensions::store::{
    AcceptedExtensionFact, ExtensionActivationRow, ExtensionOutput, RejectedExtensionFact,
};
#[cfg(all(test, feature = "engine"))]
use crate::analysis::solver::budget::BudgetStatus;
#[cfg(all(test, feature = "engine"))]
use crate::analysis::solver::store::SolverOutput;
#[cfg(all(test, feature = "engine"))]
use crate::analysis::types::store::TypeValueAliasOutput;
#[cfg(all(test, feature = "engine"))]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(all(test, feature = "engine"))]
use std::path::PathBuf;

#[cfg(all(test, feature = "engine"))]
use crate::analysis_kernel::MissingFactMeta;
#[cfg(all(test, feature = "engine"))]
use std::sync::Arc;

#[cfg(all(test, feature = "engine"))]
use crate::analysis::summaries::facts::{SummaryEventFact, SummaryFact};
#[cfg(all(test, feature = "engine"))]
use crate::analysis::values::facts::ValueFact;

#[cfg(feature = "engine")]
pub(super) const SOURCE_PROVIDER_ID: &str = "polint.source";
#[cfg(feature = "engine")]
pub(super) const GO_SYNTAX_PROVIDER_ID: &str = "polint.go.syntax";
#[cfg(feature = "engine")]
pub(super) const TS_SYNTAX_PROVIDER_ID: &str = "polint.ts.syntax";
#[cfg(feature = "engine")]
pub(super) const MODULE_GRAPH_PROVIDER_ID: &str = "polint.module_graph";
#[cfg(feature = "engine")]
pub(super) const MODULE_TOPOLOGY_PROVIDER_ID: &str = "polint.module_topology";
#[cfg(feature = "engine")]
pub(super) const SYMBOL_GRAPH_PROVIDER_ID: &str = "polint.symbol_graph";
#[cfg(feature = "engine")]
pub(crate) const SEMANTIC_MIR_PROVIDER_ID: &str = "polint.semantic_mir";
#[cfg(feature = "engine")]
#[allow(
    dead_code,
    reason = "Used by AnalysisDb CFG metadata writers retained until dual accessors are removed."
)]
pub(crate) const CFG_PROVIDER_ID: &str = "polint.cfg";
#[cfg(feature = "engine")]
#[allow(
    dead_code,
    reason = "Used by AnalysisDb call-fact metadata writers retained for tests until dual accessors are removed."
)]
pub(crate) const CALLS_PROVIDER_ID: &str = "polint.calls";
#[cfg(feature = "engine")]
pub(crate) const POLINT_ABSTRACT_DOMAINS_PROVIDER_ID: &str = "polint.abstract_domains";
#[cfg(feature = "engine")]
pub(crate) const POLINT_DIRECT_SUMMARIES_PROVIDER_ID: &str = "polint.direct_summaries";
#[cfg(feature = "engine")]
#[allow(
    dead_code,
    reason = "Entrypoint metadata writers retained until dual accessors are removed."
)]
pub(crate) const ENTRYPOINTS_PROVIDER_ID: &str = "polint.entrypoints";
#[cfg(feature = "engine")]
pub(super) const METRICS_PROVIDER_ID: &str = "polint.metrics";
#[cfg(feature = "engine")]
pub(super) const FUNCTION_SIZE_METRIC_NAME: &str = "function_size";
#[cfg(feature = "engine")]
pub(super) const CYCLOMATIC_COMPLEXITY_METRIC_NAME: &str = "cyclomatic_complexity";

#[cfg(all(test, feature = "engine"))]
use metadata::*;

mod capability;
mod completeness;
#[cfg(feature = "engine")]
mod db;
#[cfg(not(feature = "engine"))]
#[path = "thin_db.rs"]
mod db;
mod fact_index;
#[cfg(feature = "engine")]
mod fact_store;
mod facts;
pub(crate) mod go_semantic_facts;
mod ids;
#[cfg(feature = "engine")]
mod labels;
mod lang;
#[cfg(feature = "engine")]
mod metadata;
mod review;
pub(crate) mod rule;
mod span;
mod stable_key;
pub(crate) mod symbol_query;
pub(crate) mod view_index;

pub use facts::{
    BranchObligation, ComplexityMetricFact, CoverageFact, DefinitionFact, DefinitionKind,
    FileMetricFact, FunctionFact, FunctionMetricFact, GoTypeDeclFact, GoTypeDeclKind, ImportFact,
    JsxAttributeFact, ModuleEdge, ModuleEdgeKind, ModuleNode, ModuleNodeKind, PackageFact,
    ReferenceFact, ReferenceKind, ResolutionPrecision, ResolutionStatus, ResolvedImportFact,
    SourceFile, StringLiteralFact, SymbolFact, SymbolKind, SymbolNamespace, SymbolPrecision,
    SymbolResolutionStatus, TestFact, TsClassFact, TsComponentFact, UnresolvedReason,
};
#[cfg(all(test, feature = "engine"))]
pub(crate) use facts::{CachedFileAnalysis, CachedFileFacts, TS_JS_MODULE_FUNCTION_NAME};
pub use ids::{
    BranchId, DefinitionId, FileId, FunctionId, ImportId, ModuleEdgeId, ModuleNodeId, NodeId,
    PackageId, ReferenceId, ResolvedImportId, RuleId, SymbolId,
};
pub use lang::Language;
pub use span::{Span, TextRange};
pub(crate) use stable_key::{StableKeyId, StableKeyInterner};
#[cfg(all(test, feature = "engine"))]
pub(crate) use stable_key::{stable_key_for_test, test_stable_key_interner};

pub use review::ChangeStatus;
pub(crate) use review::{ChangedFile, ReviewChangeset};

pub use capability::{
    Capabilities, CapabilitySupport, CapabilitySupportStatus, CapabilitySupportView,
};
pub use completeness::{CapabilityCompleteness, CapabilityCompletenessStatus, CompletenessView};
pub use db::AnalysisDb;
#[cfg(all(test, feature = "engine"))]
pub(crate) use rule::RuleRegistry;
#[cfg(feature = "engine")]
pub(crate) use rule::rule_id_matches;
#[cfg(all(test, feature = "engine"))]
pub(crate) use rule::run_rules_with_capability_support;
#[cfg(all(test, feature = "engine"))]
pub(crate) use rule::run_rules_with_runtime_provider_blockers;
#[cfg(all(test, feature = "engine"))]
pub(crate) use rule::span_from_byte_range;
pub use rule::{Rule, RuleConfigValue, RuleCtx, RuleKind, RuleMeta, RuleOptions};
pub(crate) use rule::{RuleRuntimeViews, run_rules_observed};
#[cfg(feature = "engine")]
pub(crate) use rule::{RuleTimings, run_rules};

#[cfg(all(test, feature = "engine"))]
mod tests {
    include!("tests/batch1.rs");

    include!("tests/batch2.rs");

    include!("tests/batch3.rs");

    include!("tests/batch4.rs");

    include!("tests/batch5.rs");

    include!("tests/summary_metadata_route.rs");

    include!("tests/host_lookup_route.rs");

    include!("tests/rule_dispatch.rs");
}
