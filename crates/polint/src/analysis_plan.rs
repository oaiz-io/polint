use crate::cache::keys::deterministic_rule_options;
use crate::cache::stable_hash;
use crate::config::{LoadedConfig, RuleConfig};
use crate::core::{
    Capabilities, CapabilitySupport, CapabilitySupportStatus, CapabilitySupportView, Language,
    Rule, RuleMeta, RuleOptions, SourceFile, rule_id_matches,
};
use crate::diagnostics::{Diagnostic, Severity, TextRange};
use crate::rule_manifest::FactViewRequirement;
use crate::sdk::policy::POLICY_QUERY_VERSION;
use foldhash::{HashMap, HashSet};
use rayon::prelude::*;
#[cfg(test)]
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

pub(crate) const ANALYSIS_PLAN_SCHEMA: &str = "analysis-plan-v1";

/// Minimum estimated glob-pattern evaluations across scoped rules before
/// dispatching row computation onto the Rayon pool. Keeps small repositories on
/// the calling thread without pool synchronization overhead.
const PARALLEL_RULE_ROWS_WORK_THRESHOLD: usize = 4_096;

/// Minimum glob-pattern evaluations for a single scoped rule before splitting
/// `file_paths` across Rayon chunks when rule-level parallelism cannot engage.
const PARALLEL_SINGLE_RULE_FILES_WORK_THRESHOLD: usize = 16_384;

/// Chunk size used when parallelizing `file_paths` within a single scoped rule.
const PARALLEL_SCOPE_FILE_CHUNK_SIZE: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnalysisPlan {
    digest: String,
    rules: Vec<PlannedRule>,
    capabilities: Vec<PlannedCapability>,
    setup_checks: Vec<SetupCheck>,
    support_view: CapabilitySupportView,
    /// Whether a reader needs the abstract domains' state before and after every
    /// operation, rather than only the summary inputs the shipped deep
    /// capabilities read (function-entry and block-entry reachability, and the
    /// solver's events). No public capability asks for per-point states, so only
    /// an internal request sets it.
    per_point_domain_facts: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RulePlanInputs {
    rules: Vec<RulePlanInput>,
    diagnostics: Vec<Diagnostic>,
}

/// Canonical fact-view and capability demand unit shared by planning, provider
/// scheduling, runtime blocker checks, completeness reporting, and thin-host
/// snapshot selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FactDemand {
    SourceFiles,
    ChangedFiles,
    Packages,
    GoTypeDecls,
    GoTests,
    BranchObligations,
    TsComponents,
    TsClasses,
    JsxAttributes,
    Functions,
    Imports,
    StringLiterals,
    Events,
    /// Conservative expansion for legacy `syntax` requests lacking specific
    /// view metadata or carrying unrecognized view metadata.
    CoarseSyntax,
    FileMetrics,
    FunctionMetrics,
    ComplexityMetrics,
    ResolvedImports,
    ModuleGraph,
    Symbols,
    References,
    Calls,
    ControlFlow,
    CallGraph,
    GoTypes,
    Routes,
    DataFlow,
    Evidence,
}

impl FactDemand {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 28] = [
        Self::SourceFiles,
        Self::ChangedFiles,
        Self::Packages,
        Self::GoTypeDecls,
        Self::GoTests,
        Self::BranchObligations,
        Self::TsComponents,
        Self::TsClasses,
        Self::JsxAttributes,
        Self::Functions,
        Self::Imports,
        Self::StringLiterals,
        Self::Events,
        Self::CoarseSyntax,
        Self::FileMetrics,
        Self::FunctionMetrics,
        Self::ComplexityMetrics,
        Self::ResolvedImports,
        Self::ModuleGraph,
        Self::Symbols,
        Self::References,
        Self::Calls,
        Self::ControlFlow,
        Self::CallGraph,
        Self::GoTypes,
        Self::Routes,
        Self::DataFlow,
        Self::Evidence,
    ];

    pub(crate) const fn is_cross_file(self) -> bool {
        matches!(
            self,
            Self::ResolvedImports
                | Self::ModuleGraph
                | Self::Symbols
                | Self::References
                | Self::Calls
                | Self::ControlFlow
                | Self::CallGraph
                | Self::GoTypes
                | Self::Routes
                | Self::DataFlow
                | Self::Evidence
        )
    }

    pub(crate) const fn is_syntax_capability_view(self) -> bool {
        matches!(
            self,
            Self::SourceFiles | Self::Packages | Self::Functions | Self::GoTypeDecls
        )
    }

    #[cfg(test)]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::SourceFiles => "source_files",
            Self::ChangedFiles => "changeset",
            Self::Packages => "packages",
            Self::GoTypeDecls => "go_type_decls",
            Self::GoTests => "go_tests",
            Self::BranchObligations => "branch_obligations",
            Self::TsComponents => "ts_components",
            Self::TsClasses => "ts_classes",
            Self::JsxAttributes => "jsx_attributes",
            Self::Functions => "functions",
            Self::Imports => "imports",
            Self::StringLiterals => "string_literals",
            Self::Events => "events",
            Self::CoarseSyntax => "syntax",
            Self::FileMetrics => "file_metrics",
            Self::FunctionMetrics => "function_metrics",
            Self::ComplexityMetrics => "complexity_metrics",
            Self::ResolvedImports => "resolved_imports",
            Self::ModuleGraph => "module_graph",
            Self::Symbols => "symbols",
            Self::References => "references",
            Self::Calls => "calls",
            Self::ControlFlow => "control_flow",
            Self::CallGraph => "call_graph",
            Self::GoTypes => "go_types",
            Self::Routes => "routes",
            Self::DataFlow => "dataflow",
            Self::Evidence => "evidence",
        }
    }
}

/// Typed bitmask of syntax fact families projected into [`crate::core::AnalysisDb`]
/// when language syntax providers restore cached or freshly parsed file facts.
///
/// Cache parsing, validation, digesting, and persistence always operate on
/// complete [`crate::analysis_api::CachedFileFacts`] payloads first; this mask
/// only controls which rows are retained in memory and materialized into the DB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SyntaxRestoreMask {
    bits: u16,
}

impl SyntaxRestoreMask {
    pub(crate) const EMPTY: Self = Self { bits: 0 };
    pub(crate) const PACKAGES: Self = Self { bits: 1 << 0 };
    pub(crate) const FUNCTIONS: Self = Self { bits: 1 << 1 };
    pub(crate) const IMPORTS: Self = Self { bits: 1 << 2 };
    pub(crate) const BRANCHES: Self = Self { bits: 1 << 3 };
    pub(crate) const TESTS: Self = Self { bits: 1 << 4 };
    pub(crate) const COVERAGE: Self = Self { bits: 1 << 5 };
    pub(crate) const TS_COMPONENTS: Self = Self { bits: 1 << 6 };
    pub(crate) const TS_CLASSES: Self = Self { bits: 1 << 7 };
    pub(crate) const STRING_LITERALS: Self = Self { bits: 1 << 8 };
    pub(crate) const JSX_ATTRIBUTES: Self = Self { bits: 1 << 9 };
    pub(crate) const GO_TYPES: Self = Self { bits: 1 << 10 };
    pub(crate) const ALL: Self = Self {
        bits: Self::PACKAGES.bits
            | Self::FUNCTIONS.bits
            | Self::IMPORTS.bits
            | Self::BRANCHES.bits
            | Self::TESTS.bits
            | Self::COVERAGE.bits
            | Self::TS_COMPONENTS.bits
            | Self::TS_CLASSES.bits
            | Self::STRING_LITERALS.bits
            | Self::JSX_ATTRIBUTES.bits
            | Self::GO_TYPES.bits,
    };

    pub(crate) const fn union(self, other: Self) -> Self {
        Self {
            bits: self.bits | other.bits,
        }
    }

    pub(crate) const fn contains(self, other: Self) -> bool {
        (self.bits & other.bits) == other.bits
    }

    pub(crate) const fn is_all(self) -> bool {
        self.bits == Self::ALL.bits
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.bits == 0
    }

    pub(crate) const fn packages(self) -> bool {
        self.contains(Self::PACKAGES)
    }

    pub(crate) const fn functions(self) -> bool {
        self.contains(Self::FUNCTIONS)
    }

    pub(crate) const fn imports(self) -> bool {
        self.contains(Self::IMPORTS)
    }

    pub(crate) const fn branches(self) -> bool {
        self.contains(Self::BRANCHES)
    }

    pub(crate) const fn tests(self) -> bool {
        self.contains(Self::TESTS)
    }

    pub(crate) const fn coverage(self) -> bool {
        self.contains(Self::COVERAGE)
    }

    pub(crate) const fn ts_components(self) -> bool {
        self.contains(Self::TS_COMPONENTS)
    }

    pub(crate) const fn ts_classes(self) -> bool {
        self.contains(Self::TS_CLASSES)
    }

    pub(crate) const fn string_literals(self) -> bool {
        self.contains(Self::STRING_LITERALS)
    }

    pub(crate) const fn jsx_attributes(self) -> bool {
        self.contains(Self::JSX_ATTRIBUTES)
    }

    pub(crate) const fn go_types(self) -> bool {
        self.contains(Self::GO_TYPES)
    }

    /// Closes the mask over foreign-key and join invariants so every restored
    /// row preserves its exact consumer-visible IDs and relationships.
    pub(crate) const fn with_required_joins(self) -> Self {
        let mut bits = self.bits;
        if (bits & (Self::BRANCHES.bits | Self::COVERAGE.bits)) != 0 {
            bits |= Self::BRANCHES.bits | Self::COVERAGE.bits;
        }
        if (bits & (Self::BRANCHES.bits | Self::TESTS.bits | Self::TS_COMPONENTS.bits)) != 0 {
            bits |= Self::FUNCTIONS.bits;
        }
        Self { bits }
    }

    /// Returns whether this mask satisfies every syntax fact family (and
    /// required join family) reachable by `demand`.
    pub(crate) const fn covers_demand(self, demand: FactDemand) -> bool {
        match demand {
            FactDemand::SourceFiles | FactDemand::ChangedFiles => true,
            FactDemand::Packages => self.packages(),
            FactDemand::GoTypeDecls => self.go_types(),
            FactDemand::GoTests => self.tests() && self.functions(),
            FactDemand::BranchObligations => self.branches() && self.coverage() && self.functions(),
            FactDemand::TsComponents => self.ts_components() && self.functions(),
            FactDemand::TsClasses => self.ts_classes(),
            FactDemand::JsxAttributes => self.jsx_attributes(),
            FactDemand::Functions
            | FactDemand::FileMetrics
            | FactDemand::FunctionMetrics
            | FactDemand::ComplexityMetrics => self.functions(),
            FactDemand::Imports => self.imports(),
            FactDemand::StringLiterals => self.string_literals(),
            FactDemand::Events
            | FactDemand::CoarseSyntax
            | FactDemand::ResolvedImports
            | FactDemand::ModuleGraph
            | FactDemand::Symbols
            | FactDemand::References
            | FactDemand::Calls
            | FactDemand::ControlFlow
            | FactDemand::CallGraph
            | FactDemand::GoTypes
            | FactDemand::Routes
            | FactDemand::DataFlow
            | FactDemand::Evidence => self.is_all(),
        }
    }

    /// Drops syntax fact vectors excluded by this mask after complete payload
    /// validation and cache persistence have already finished.
    pub(crate) fn project_cached_file_facts(
        self,
        facts: &mut crate::analysis_api::CachedFileFacts,
    ) {
        let mask = self.with_required_joins();
        if mask.is_all() {
            return;
        }
        let crate::analysis_api::CachedFileFacts {
            packages,
            functions,
            imports,
            branches,
            tests,
            coverage,
            ts_components,
            ts_classes,
            string_literals,
            jsx_attributes,
            go_types,
        } = facts;
        if !mask.packages() {
            *packages = Vec::new();
        }
        if !mask.functions() {
            *functions = Vec::new();
        }
        if !mask.imports() {
            *imports = Vec::new();
        }
        if !mask.branches() {
            *branches = Vec::new();
        }
        if !mask.tests() {
            *tests = Vec::new();
        }
        if !mask.coverage() {
            *coverage = Vec::new();
        }
        if !mask.ts_components() {
            *ts_components = Vec::new();
        }
        if !mask.ts_classes() {
            *ts_classes = Vec::new();
        }
        if !mask.string_literals() {
            *string_literals = Vec::new();
        }
        if !mask.jsx_attributes() {
            *jsx_attributes = Vec::new();
        }
        if !mask.go_types() {
            *go_types = Vec::new();
        }
    }
}

/// Whether `provider_id` is a syntax language provider.
pub(crate) fn is_syntax_provider(provider_id: &str) -> bool {
    matches!(provider_id, "polint.go.syntax" | "polint.ts.syntax")
}

/// Whether `provider_id` belongs to the shallow source/syntax/metrics subset.
pub(crate) fn is_shallow_provider(provider_id: &str) -> bool {
    matches!(
        provider_id,
        "polint.source" | "polint.go.syntax" | "polint.ts.syntax" | "polint.metrics"
    )
}

/// Maps canonical demand and the enabled shallow provider set to the exact
/// syntax families reachable by rules and downstream providers.
///
/// Falls back conservatively to [`SyntaxRestoreMask::ALL`] whenever any
/// non-shallow provider, engine query, legacy coarse syntax request, or
/// uncertain demand is present.
pub(crate) fn syntax_restore_mask_for_demand(
    demands: &BTreeSet<FactDemand>,
    enabled_providers: &BTreeSet<&'static str>,
) -> SyntaxRestoreMask {
    if !enabled_providers.iter().all(|id| is_shallow_provider(id)) {
        return SyntaxRestoreMask::ALL;
    }

    let syntax_provider_enabled = enabled_providers.iter().any(|id| is_syntax_provider(id));
    if demands.is_empty() {
        return if syntax_provider_enabled {
            SyntaxRestoreMask::ALL
        } else {
            SyntaxRestoreMask::EMPTY
        };
    }

    let mut mask = SyntaxRestoreMask::EMPTY;
    for &demand in demands {
        match demand {
            FactDemand::SourceFiles | FactDemand::ChangedFiles => {}
            FactDemand::Packages => mask = mask.union(SyntaxRestoreMask::PACKAGES),
            FactDemand::GoTypeDecls => mask = mask.union(SyntaxRestoreMask::GO_TYPES),
            FactDemand::GoTests => {
                mask = mask
                    .union(SyntaxRestoreMask::TESTS)
                    .union(SyntaxRestoreMask::FUNCTIONS);
            }
            FactDemand::BranchObligations => {
                mask = mask
                    .union(SyntaxRestoreMask::BRANCHES)
                    .union(SyntaxRestoreMask::COVERAGE)
                    .union(SyntaxRestoreMask::FUNCTIONS);
            }
            FactDemand::TsComponents => {
                mask = mask
                    .union(SyntaxRestoreMask::TS_COMPONENTS)
                    .union(SyntaxRestoreMask::FUNCTIONS);
            }
            FactDemand::TsClasses => mask = mask.union(SyntaxRestoreMask::TS_CLASSES),
            FactDemand::JsxAttributes => mask = mask.union(SyntaxRestoreMask::JSX_ATTRIBUTES),
            FactDemand::Functions
            | FactDemand::FileMetrics
            | FactDemand::FunctionMetrics
            | FactDemand::ComplexityMetrics => {
                mask = mask.union(SyntaxRestoreMask::FUNCTIONS);
            }
            FactDemand::Imports => mask = mask.union(SyntaxRestoreMask::IMPORTS),
            FactDemand::StringLiterals => {
                mask = mask.union(SyntaxRestoreMask::STRING_LITERALS);
            }
            FactDemand::Events
            | FactDemand::CoarseSyntax
            | FactDemand::ResolvedImports
            | FactDemand::ModuleGraph
            | FactDemand::Symbols
            | FactDemand::References
            | FactDemand::Calls
            | FactDemand::ControlFlow
            | FactDemand::CallGraph
            | FactDemand::GoTypes
            | FactDemand::Routes
            | FactDemand::DataFlow
            | FactDemand::Evidence => return SyntaxRestoreMask::ALL,
        }
    }

    if enabled_providers.contains("polint.metrics") {
        mask = mask.union(SyntaxRestoreMask::FUNCTIONS);
    }

    mask.with_required_joins()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedFactView {
    Supported(FactDemand),
    Unsupported,
}

fn parse_fact_view_type(view_type: &str) -> Option<ParsedFactView> {
    let parsed = match view_type {
        "SourceFiles" => ParsedFactView::Supported(FactDemand::SourceFiles),
        "ChangedFiles" => ParsedFactView::Supported(FactDemand::ChangedFiles),
        "Packages" => ParsedFactView::Supported(FactDemand::Packages),
        "GoTypeDecls" => ParsedFactView::Supported(FactDemand::GoTypeDecls),
        "GoTests" => ParsedFactView::Supported(FactDemand::GoTests),
        "BranchObligations" => ParsedFactView::Supported(FactDemand::BranchObligations),
        "TsComponents" => ParsedFactView::Supported(FactDemand::TsComponents),
        "TsClasses" => ParsedFactView::Supported(FactDemand::TsClasses),
        "JsxAttributes" => ParsedFactView::Supported(FactDemand::JsxAttributes),
        "Functions" => ParsedFactView::Supported(FactDemand::Functions),
        "Imports" => ParsedFactView::Supported(FactDemand::Imports),
        "StringLiterals" => ParsedFactView::Supported(FactDemand::StringLiterals),
        "Events" => ParsedFactView::Supported(FactDemand::Events),
        "FileMetrics" => ParsedFactView::Supported(FactDemand::FileMetrics),
        "FunctionMetrics" => ParsedFactView::Supported(FactDemand::FunctionMetrics),
        "ComplexityMetrics" => ParsedFactView::Supported(FactDemand::ComplexityMetrics),
        "ResolvedImports" => ParsedFactView::Supported(FactDemand::ResolvedImports),
        "ModuleGraphFacts" => ParsedFactView::Supported(FactDemand::ModuleGraph),
        "Symbols" => ParsedFactView::Supported(FactDemand::Symbols),
        "References" => ParsedFactView::Supported(FactDemand::References),
        "Calls" => ParsedFactView::Supported(FactDemand::Calls),
        "ControlFlow" => ParsedFactView::Supported(FactDemand::ControlFlow),
        "CallGraph" => ParsedFactView::Supported(FactDemand::CallGraph),
        "GoTypes" => ParsedFactView::Supported(FactDemand::GoTypes),
        "Routes" => ParsedFactView::Supported(FactDemand::Routes),
        "DataFlow" => ParsedFactView::Supported(FactDemand::DataFlow),
        "Cfg" | "CoverageFacts" | "TestSuiteMetrics" => ParsedFactView::Unsupported,
        _ => return None,
    };
    Some(parsed)
}

pub(crate) fn fact_demand_for_capability_name(capability: &str) -> Option<FactDemand> {
    match capability {
        "syntax" => Some(FactDemand::CoarseSyntax),
        "source_files" => Some(FactDemand::SourceFiles),
        "changeset" => Some(FactDemand::ChangedFiles),
        "packages" => Some(FactDemand::Packages),
        "go_type_decls" => Some(FactDemand::GoTypeDecls),
        "go_tests" => Some(FactDemand::GoTests),
        "branch_obligations" => Some(FactDemand::BranchObligations),
        "ts_components" => Some(FactDemand::TsComponents),
        "ts_classes" => Some(FactDemand::TsClasses),
        "jsx_attributes" => Some(FactDemand::JsxAttributes),
        "functions" => Some(FactDemand::Functions),
        "imports" => Some(FactDemand::Imports),
        "string_literals" => Some(FactDemand::StringLiterals),
        "events" => Some(FactDemand::Events),
        "file_metrics" => Some(FactDemand::FileMetrics),
        "function_metrics" => Some(FactDemand::FunctionMetrics),
        "complexity_metrics" => Some(FactDemand::ComplexityMetrics),
        "resolved_imports" => Some(FactDemand::ResolvedImports),
        "module_graph" => Some(FactDemand::ModuleGraph),
        "symbols" => Some(FactDemand::Symbols),
        "references" => Some(FactDemand::References),
        "calls" => Some(FactDemand::Calls),
        "control_flow" => Some(FactDemand::ControlFlow),
        "call_graph" => Some(FactDemand::CallGraph),
        "go_types" => Some(FactDemand::GoTypes),
        "routes" => Some(FactDemand::Routes),
        "dataflow" => Some(FactDemand::DataFlow),
        "evidence" => Some(FactDemand::Evidence),
        _ => None,
    }
}

pub(crate) fn normalized_fact_views(fact_views: &[FactViewRequirement]) -> Vec<String> {
    let mut normalized = BTreeSet::new();
    for view in fact_views {
        let view_type = view.view_type.trim();
        if !view_type.is_empty() {
            normalized.insert(view_type.to_string());
        } else {
            let canonical_path = view.canonical_path.trim();
            if !canonical_path.is_empty() {
                normalized.insert(canonical_path.to_string());
            } else {
                // Preserve malformed metadata as an unrecognized sentinel so it
                // cannot silently collapse into an empty view list.
                normalized.insert("<unknown>".to_string());
            }
        }
    }
    normalized.into_iter().collect()
}

pub(crate) fn fact_demands_for_single_capability_and_views(
    capability: &str,
    normalized_views: &[String],
) -> BTreeSet<FactDemand> {
    if capability == "syntax" {
        if normalized_views.is_empty()
            || normalized_views
                .iter()
                .any(|view| parse_fact_view_type(view).is_none())
        {
            return BTreeSet::from([FactDemand::CoarseSyntax]);
        }
        let refined = normalized_views
            .iter()
            .filter_map(|view| match parse_fact_view_type(view) {
                Some(ParsedFactView::Supported(demand)) if demand.is_syntax_capability_view() => {
                    Some(demand)
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        return if refined.is_empty() {
            BTreeSet::from([FactDemand::CoarseSyntax])
        } else {
            refined
        };
    }
    fact_demand_for_capability_name(capability)
        .into_iter()
        .collect()
}

pub(crate) fn fact_demands_for_names_and_views<S: AsRef<str>>(
    requested_capabilities: &[S],
    normalized_views: &[String],
) -> BTreeSet<FactDemand> {
    let mut demands = BTreeSet::new();
    for capability in requested_capabilities {
        demands.extend(fact_demands_for_single_capability_and_views(
            capability.as_ref(),
            normalized_views,
        ));
    }
    for view in normalized_views {
        match parse_fact_view_type(view) {
            Some(ParsedFactView::Supported(demand)) => {
                demands.insert(demand);
            }
            Some(ParsedFactView::Unsupported) => {}
            None => {
                // Unknown metadata must never silently narrow provider or
                // snapshot demand.
                demands.insert(FactDemand::CoarseSyntax);
            }
        }
    }
    demands
}

pub(crate) fn fact_demands_for_capabilities_and_views(
    capabilities: Capabilities,
    fact_views: &[FactViewRequirement],
) -> BTreeSet<FactDemand> {
    let requested = capabilities.requested_names().collect::<Vec<_>>();
    let normalized = normalized_fact_views(fact_views);
    fact_demands_for_names_and_views(&requested, &normalized)
}

#[derive(Debug, Clone)]
struct RulePlanInput {
    meta: RuleMeta,
    capabilities: Capabilities,
    fact_views: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedRule {
    pub(crate) id: String,
    pub(crate) description: String,
    pub(crate) severity: Severity,
    pub(crate) requested_capabilities: Vec<String>,
    /// Requested capabilities the rule runs without when they are unavailable.
    pub(crate) optional_capabilities: Vec<String>,
    /// Normalized, deterministically deduplicated SDK fact-view type names
    /// declared by the rule (empty for capability-only rules).
    pub(crate) fact_views: Vec<String>,
    pub(crate) files: Vec<String>,
    pub(crate) allow_files: Vec<String>,
    pub(crate) options_digest: String,
}

impl PlannedRule {
    /// Whether every hard (non-optional) public capability requested by this
    /// rule is supported by `support_view`. Internal engine-only triggers
    /// (`evidence`) are allowed through for internal plans.
    pub(crate) fn has_supported_hard_requirements(
        &self,
        support_view: &CapabilitySupportView,
    ) -> bool {
        self.requested_capabilities.iter().all(|capability| {
            capability == "evidence"
                || self.optional_capabilities.contains(capability)
                || support_view.status_for(capability) == Some(CapabilitySupportStatus::Supported)
        })
    }

    pub(crate) fn fact_demands(&self) -> BTreeSet<FactDemand> {
        fact_demands_for_names_and_views(&self.requested_capabilities, &self.fact_views)
    }

    pub(crate) fn fact_demands_for_capability(&self, capability: &str) -> BTreeSet<FactDemand> {
        fact_demands_for_single_capability_and_views(capability, &self.fact_views)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedCapability {
    pub(crate) capability: String,
    pub(crate) language: Option<Language>,
    pub(crate) status: CapabilitySupportStatus,
    pub(crate) rules: Vec<String>,
    pub(crate) reason: Option<String>,
    pub(crate) hint: Option<String>,
    pub(crate) docs_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetupCheck {
    pub(crate) id: String,
    pub(crate) capability: String,
    pub(crate) language: Option<Language>,
    pub(crate) status: String,
    pub(crate) reason: Option<String>,
    pub(crate) hint: Option<String>,
    pub(crate) docs_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg(test)]
pub(crate) struct ExplainPlanReport {
    pub(crate) schema: String,
    pub(crate) digest: String,
    pub(crate) rules: Vec<ExplainPlanRule>,
    pub(crate) capabilities: Vec<ExplainPlanCapability>,
    pub(crate) setup_checks: Vec<ExplainPlanSetupCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg(test)]
pub(crate) struct ExplainPlanRule {
    pub(crate) id: String,
    pub(crate) description: String,
    pub(crate) severity: Severity,
    pub(crate) capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg(test)]
pub(crate) struct ExplainPlanCapability {
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) rules: Vec<String>,
    pub(crate) reason: Option<String>,
    pub(crate) hint: Option<String>,
    pub(crate) docs_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg(test)]
pub(crate) struct ExplainPlanSetupCheck {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) message: String,
    pub(crate) docs_path: Option<String>,
}

impl AnalysisPlan {
    pub(crate) fn empty() -> Self {
        Self::finish(Vec::new(), Vec::new(), Vec::new())
    }

    #[allow(dead_code)]
    pub(crate) fn from_rules(
        rules: &[Rule],
        enabled: Option<&BTreeSet<String>>,
        options: &BTreeMap<String, RuleOptions>,
    ) -> Self {
        let inputs = RulePlanInputs::collect(rules, enabled);
        Self::from_inputs(&inputs, options)
    }

    pub(crate) fn from_inputs(
        inputs: &RulePlanInputs,
        options: &BTreeMap<String, RuleOptions>,
    ) -> Self {
        let mut planned_rules = inputs
            .rules
            .iter()
            .map(|input| {
                let capabilities = requested_capabilities(input.capabilities);
                let default_options = RuleOptions::default();
                let rule_options = options.get(&input.meta.id).unwrap_or(&default_options);
                let options_digest = deterministic_rule_options(rule_options);

                PlannedRule {
                    id: input.meta.id.clone(),
                    description: input.meta.description.clone(),
                    severity: rule_options.severity.unwrap_or(input.meta.severity),
                    requested_capabilities: capabilities,
                    optional_capabilities: input
                        .capabilities
                        .optional_names()
                        .map(str::to_string)
                        .collect(),
                    fact_views: input.fact_views.clone(),
                    files: rule_options.files.clone(),
                    allow_files: rule_options.allow_files.clone(),
                    options_digest,
                }
            })
            .collect::<Vec<_>>();
        planned_rules.sort_by(|left, right| {
            (
                left.id.as_str(),
                left.description.as_str(),
                left.severity.to_string(),
            )
                .cmp(&(
                    right.id.as_str(),
                    right.description.as_str(),
                    right.severity.to_string(),
                ))
        });

        let capabilities = plan_capabilities(&planned_rules);

        Self::finish(planned_rules, capabilities, Vec::new())
    }

    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    #[allow(dead_code)]
    pub(crate) fn rules(&self) -> &[PlannedRule] {
        &self.rules
    }

    #[allow(dead_code)]
    pub(crate) fn capabilities(&self) -> &[PlannedCapability] {
        &self.capabilities
    }

    pub(crate) fn requests_capability(&self, capability: &str) -> bool {
        self.capabilities
            .iter()
            .any(|planned| planned.capability == capability)
    }

    /// Union of canonical fact demands across all active planned rules whose
    /// hard requirements are supported.
    pub(crate) fn active_demand(&self) -> BTreeSet<FactDemand> {
        let mut demands = BTreeSet::new();
        for rule in &self.rules {
            if !rule.has_supported_hard_requirements(&self.support_view) {
                continue;
            }
            demands.extend(rule.fact_demands());
        }
        demands
    }

    /// Whether every active planned rule requests exclusively `ChangedFiles`
    /// (plus optional zero-view rules), with at least one active rule
    /// requesting `ChangedFiles` via explicit macro-derived fact views.
    ///
    /// Returns `false` whenever any rule requests `SourceFiles`, syntax,
    /// metrics, deep, or graph views, optional capabilities, unsupported
    /// capabilities, coarse legacy capabilities without `fact_views`, unknown
    /// view metadata, or per-point domain facts, or when no active rule
    /// requests `ChangedFiles`.
    pub(crate) fn is_exclusively_changed_files(&self) -> bool {
        if self.per_point_domain_facts || self.rules.is_empty() {
            return false;
        }
        let mut saw_changed_files = false;
        for rule in &self.rules {
            if !rule.has_supported_hard_requirements(&self.support_view) {
                return false;
            }
            if !rule.optional_capabilities.is_empty() {
                return false;
            }
            if rule.requested_capabilities.is_empty() && rule.fact_views.is_empty() {
                continue;
            }
            // Coarse legacy capability declarations lack typed fact-view
            // metadata and must never silently narrow discovery.
            if rule.fact_views.is_empty() {
                return false;
            }
            if rule
                .requested_capabilities
                .iter()
                .any(|capability| capability != "changeset")
            {
                return false;
            }
            for view in &rule.fact_views {
                match parse_fact_view_type(view) {
                    Some(ParsedFactView::Supported(FactDemand::ChangedFiles)) => {
                        saw_changed_files = true;
                    }
                    _ => return false,
                }
            }
        }
        saw_changed_files
    }

    /// Derives the syntax restore projection mask for this plan and its
    /// scheduled provider closure, falling back conservatively to
    /// [`SyntaxRestoreMask::ALL`] whenever any active rule carries unknown or
    /// broad demand.
    pub(crate) fn syntax_restore_mask(
        &self,
        active_demand: &BTreeSet<FactDemand>,
        enabled_providers: &BTreeSet<&'static str>,
    ) -> SyntaxRestoreMask {
        if self.per_point_domain_facts {
            return SyntaxRestoreMask::ALL;
        }
        let mut extra = SyntaxRestoreMask::EMPTY;
        for rule in &self.rules {
            if !rule.has_supported_hard_requirements(&self.support_view) {
                continue;
            }
            for capability in &rule.requested_capabilities {
                if capability == "coverage_facts" {
                    extra = extra.union(SyntaxRestoreMask::COVERAGE.with_required_joins());
                    continue;
                }
                if matches!(capability.as_str(), "cfg" | "test_suite_metrics") {
                    continue;
                }
                if fact_demand_for_capability_name(capability).is_none() {
                    return SyntaxRestoreMask::ALL;
                }
            }
        }
        syntax_restore_mask_for_demand(active_demand, enabled_providers).union(extra)
    }

    /// Independently verifies that `mask` covers every syntax family required
    /// by every active planned rule, including unknown capabilities/views and
    /// join relationships.
    pub(crate) fn syntax_restore_mask_covers_active_rules(&self, mask: SyntaxRestoreMask) -> bool {
        if self.per_point_domain_facts && !mask.is_all() {
            return false;
        }
        let closed = mask.with_required_joins();
        if closed != mask {
            return false;
        }
        for rule in &self.rules {
            if !rule.has_supported_hard_requirements(&self.support_view) {
                continue;
            }
            for demand in rule.fact_demands() {
                if !mask.covers_demand(demand) {
                    return false;
                }
            }
            for capability in &rule.requested_capabilities {
                if capability == "coverage_facts" {
                    if !mask.contains(SyntaxRestoreMask::COVERAGE.with_required_joins()) {
                        return false;
                    }
                    continue;
                }
                if matches!(capability.as_str(), "cfg" | "test_suite_metrics") {
                    continue;
                }
                if fact_demand_for_capability_name(capability).is_none() && !mask.is_all() {
                    return false;
                }
            }
            if rule
                .fact_views
                .iter()
                .any(|view| parse_fact_view_type(view).is_none())
                && !mask.is_all()
            {
                return false;
            }
        }
        true
    }

    /// See [`AnalysisPlan::per_point_domain_facts`]: false for every plan built
    /// from rules or capability names.
    pub(crate) fn requests_per_point_domain_facts(&self) -> bool {
        self.per_point_domain_facts
    }

    /// The same plan, asking the abstract domains for every per-point state.
    #[cfg(all(test, feature = "lang-go"))]
    pub(crate) fn with_per_point_domain_facts(mut self) -> Self {
        self.per_point_domain_facts = true;
        self.digest = plan_digest(
            &self.rules,
            &self.capabilities,
            &self.setup_checks,
            self.per_point_domain_facts,
        );
        self
    }

    pub(crate) fn requests_any_capability(&self, capabilities: &[&str]) -> bool {
        capabilities
            .iter()
            .any(|capability| self.requests_capability(capability))
    }

    pub(crate) fn rules_for_capability_matching_files(
        &self,
        capability: &str,
        files: &[&SourceFile],
    ) -> Vec<String> {
        self.rules
            .iter()
            .filter(|rule| rule_requests_capability(rule, capability))
            .filter(|rule| rule_matches_any_file(rule, files))
            .map(|rule| rule.id.clone())
            .collect()
    }

    /// The rules matching any of `files` that name `capability` themselves, not
    /// through another capability that depends on it: a deep analysis depends on
    /// symbols and references, but a rule asking only for `calls` does not read
    /// them.
    pub(crate) fn rules_requesting_capability_directly_matching_files(
        &self,
        capability: &str,
        files: &[&SourceFile],
    ) -> Vec<String> {
        self.rules
            .iter()
            .filter(|rule| {
                rule.requested_capabilities
                    .iter()
                    .any(|requested| requested == capability)
            })
            .filter(|rule| rule_matches_any_file(rule, files))
            .map(|rule| rule.id.clone())
            .collect()
    }

    #[allow(dead_code)]
    pub(crate) fn setup_checks(&self) -> &[SetupCheck] {
        &self.setup_checks
    }

    pub(crate) fn support_view(&self) -> &CapabilitySupportView {
        &self.support_view
    }

    /// Build per-rule execution rows for silent-rule diagnosis.
    ///
    /// One row per planned rule, preserving the plan's rule order.
    /// `files_in_scope` counts analyzed files that pass this rule's `files` /
    /// `allow_files` filters (post-discovery). Capability skips set
    /// `planned = false` and copy the existing `polint/capability` diagnostic
    /// message into `skipped_reason`.
    pub(crate) fn rule_execution_rows(
        &self,
        options: &BTreeMap<String, RuleOptions>,
        file_paths: &[&str],
        diagnostics: &[Diagnostic],
        observed_events: &BTreeMap<String, u64>,
        timings: &crate::core::RuleTimings,
    ) -> Vec<crate::diagnostics::RuleExecutionRow> {
        self.rule_execution_rows_with_jobs(
            options,
            file_paths,
            diagnostics,
            observed_events,
            timings,
            crate::jobs::resolved_job_count(),
        )
    }

    fn rule_execution_rows_with_jobs(
        &self,
        options: &BTreeMap<String, RuleOptions>,
        file_paths: &[&str],
        diagnostics: &[Diagnostic],
        observed_events: &BTreeMap<String, u64>,
        timings: &crate::core::RuleTimings,
        jobs: usize,
    ) -> Vec<crate::diagnostics::RuleExecutionRow> {
        if self.rules.is_empty() {
            return Vec::new();
        }

        let lookup = RowLookup::new(&self.support_view, diagnostics);
        match select_row_execution_mode(&self.rules, options, file_paths.len(), jobs) {
            RowExecutionMode::ParallelRules => self
                .rules
                .par_iter()
                .map(|rule| {
                    build_rule_execution_row(
                        rule,
                        options,
                        file_paths,
                        observed_events,
                        timings,
                        &lookup,
                        false,
                    )
                })
                .collect(),
            RowExecutionMode::SerialRules { parallelize_files } => self
                .rules
                .iter()
                .map(|rule| {
                    build_rule_execution_row(
                        rule,
                        options,
                        file_paths,
                        observed_events,
                        timings,
                        &lookup,
                        parallelize_files,
                    )
                })
                .collect(),
        }
    }

    pub(crate) fn diagnostics(&self) -> Vec<Diagnostic> {
        self.capabilities
            .iter()
            .filter(|capability| capability.status != CapabilitySupportStatus::Supported)
            .flat_map(|capability| {
                capability
                    .rules
                    .iter()
                    .map(|rule_id| capability_diagnostic(capability, rule_id))
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn explain_report(&self) -> ExplainPlanReport {
        ExplainPlanReport {
            schema: ANALYSIS_PLAN_SCHEMA.to_string(),
            digest: self.digest.clone(),
            rules: self
                .rules
                .iter()
                .map(|rule| ExplainPlanRule {
                    id: rule.id.clone(),
                    description: rule.description.clone(),
                    severity: rule.severity,
                    capabilities: rule.requested_capabilities.clone(),
                })
                .collect(),
            capabilities: self
                .capabilities
                .iter()
                .map(|capability| ExplainPlanCapability {
                    name: capability.capability.clone(),
                    status: capability_status_json(&capability.status).to_string(),
                    rules: capability.rules.clone(),
                    reason: capability.reason.clone(),
                    hint: capability.hint.clone(),
                    docs_path: capability.docs_path.clone(),
                })
                .collect(),
            setup_checks: self
                .setup_checks
                .iter()
                .map(|check| ExplainPlanSetupCheck {
                    id: check.id.clone(),
                    status: check.status.clone(),
                    message: setup_check_message(check),
                    docs_path: check.docs_path.clone(),
                })
                .collect(),
        }
    }

    pub(crate) fn from_capability_names(names: &[&str]) -> Self {
        let rules = vec![PlannedRule {
            id: "polint/requested-capabilities".to_string(),
            description: "Requested capability analysis".to_string(),
            severity: Severity::Warn,
            requested_capabilities: names.iter().map(|name| (*name).to_string()).collect(),
            optional_capabilities: Vec::new(),
            fact_views: Vec::new(),
            files: Vec::new(),
            allow_files: Vec::new(),
            options_digest: deterministic_rule_options(&RuleOptions::default()),
        }];
        let capabilities = plan_capabilities(&rules);
        Self::finish(rules, capabilities, Vec::new())
    }

    /// A plan that requests enough capabilities to exercise the whole analysis
    /// pipeline (module/symbol graphs + the interprocedural/semantic stages + the
    /// metric stages). Use this in tests and eval fixtures that assert on deep
    /// facts (call graph, points-to, reachability, semantic graph, RTA, …) so the
    /// kernel's capability-closure schedule includes the deep providers. Mirrors
    /// what a rule requesting a graph capability would trigger in production.
    #[cfg(all(test, feature = "lang-go", feature = "lang-typescript"))]
    pub(crate) fn full_pipeline_for_test() -> Self {
        Self::from_capability_names_for_test(&[
            "dataflow",
            // Go data flow is answered by the taint solver alone; control flow
            // keeps the Go CFG, points-to, domains and summaries in the plan.
            "control_flow",
            "symbols",
            "references",
            "file_metrics",
            "function_metrics",
            "complexity_metrics",
        ])
    }

    #[cfg(test)]
    pub(crate) fn from_capability_names_for_test(names: &[&str]) -> Self {
        let rules = vec![PlannedRule {
            id: "test/requested-capabilities".to_string(),
            description: "Test rule".to_string(),
            severity: Severity::Warn,
            requested_capabilities: names.iter().map(|name| (*name).to_string()).collect(),
            optional_capabilities: Vec::new(),
            fact_views: Vec::new(),
            files: Vec::new(),
            allow_files: Vec::new(),
            options_digest: deterministic_rule_options(&RuleOptions::default()),
        }];
        let capabilities = plan_capabilities(&rules);
        Self::finish(rules, capabilities, Vec::new())
    }

    fn finish(
        rules: Vec<PlannedRule>,
        capabilities: Vec<PlannedCapability>,
        setup_checks: Vec<SetupCheck>,
    ) -> Self {
        let support_view = CapabilitySupportView::new(
            capabilities
                .iter()
                .map(|capability| CapabilitySupport {
                    capability: capability.capability.clone(),
                    language: capability.language,
                    status: capability.status.clone(),
                    rules: capability.rules.clone(),
                    reason: capability.reason.clone(),
                    hint: capability.hint.clone(),
                    docs_path: capability.docs_path.clone(),
                })
                .collect(),
        );
        let digest = plan_digest(&rules, &capabilities, &setup_checks, false);

        Self {
            digest,
            rules,
            capabilities,
            setup_checks,
            support_view,
            per_point_domain_facts: false,
        }
    }
}

#[cfg(test)]
impl ExplainPlanReport {
    pub(crate) fn to_human(&self) -> String {
        let mut out = String::new();
        out.push_str("Analysis plan\n");
        out.push_str(&format!("Digest: {}\n\n", self.digest));

        out.push_str("Rules\n");
        if self.rules.is_empty() {
            out.push_str("- none\n");
        } else {
            for rule in &self.rules {
                let capabilities = if rule.capabilities.is_empty() {
                    "none".to_string()
                } else {
                    rule.capabilities.join(", ")
                };
                out.push_str(&format!(
                    "- {} [{}]: {} (capabilities: {})\n",
                    rule.id, rule.severity, rule.description, capabilities
                ));
            }
        }

        out.push_str("\nCapabilities\n");
        if self.capabilities.is_empty() {
            out.push_str("- none\n");
        } else {
            for capability in &self.capabilities {
                let rules = if capability.rules.is_empty() {
                    "none".to_string()
                } else {
                    capability.rules.join(", ")
                };
                out.push_str(&format!(
                    "- {}: {} (rules: {})",
                    capability.name, capability.status, rules
                ));
                if let Some(reason) = &capability.reason {
                    out.push_str(&format!(" - {reason}"));
                }
                if let Some(hint) = &capability.hint {
                    out.push_str(&format!(" Hint: {hint}"));
                }
                if let Some(docs_path) = &capability.docs_path {
                    out.push_str(&format!(" See: {docs_path}"));
                }
                out.push('\n');
            }
        }

        out.push_str("\nSetup checks\n");
        if self.setup_checks.is_empty() {
            out.push_str("- none\n");
        } else {
            for check in &self.setup_checks {
                out.push_str(&format!(
                    "- {}: {} - {}",
                    check.id, check.status, check.message
                ));
                if let Some(docs_path) = &check.docs_path {
                    out.push_str(&format!(" See: {docs_path}"));
                }
                out.push('\n');
            }
        }

        out
    }
}

impl RulePlanInputs {
    pub(crate) fn collect(rules: &[Rule], enabled: Option<&BTreeSet<String>>) -> Self {
        let mut inputs = Vec::new();
        let mut diagnostics = Vec::new();

        for rule in rules {
            let meta = match catch_unwind(AssertUnwindSafe(|| rule.meta())) {
                Ok(meta) => meta,
                Err(_) => {
                    diagnostics.push(internal_plan_error("unknown", "rule metadata panicked"));
                    continue;
                }
            };

            if let Some(enabled) = enabled
                && !enabled
                    .iter()
                    .any(|pattern| rule_id_matches(pattern, &meta.id))
            {
                continue;
            }

            let (capabilities, fact_views) =
                match catch_unwind(AssertUnwindSafe(|| rule.capabilities())) {
                    Ok(capabilities) => (capabilities, normalized_fact_views(rule.fact_views())),
                    Err(_) => {
                        diagnostics.push(capability_collection_error(&meta));
                        (Capabilities::new(), Vec::new())
                    }
                };

            inputs.push(RulePlanInput {
                meta,
                capabilities,
                fact_views,
            });
        }

        Self {
            rules: inputs,
            diagnostics,
        }
    }

    pub(crate) fn collect_host_rules(
        entries: &[crate::snapshot_protocol::HostRuleEntry],
        enabled: Option<&BTreeSet<String>>,
    ) -> Self {
        use crate::snapshot_protocol::HostRuleEntry;

        let mut inputs = Vec::new();
        let mut diagnostics = Vec::new();

        for entry in entries {
            match entry {
                HostRuleEntry::MetaPanic => {
                    diagnostics.push(internal_plan_error("unknown", "rule metadata panicked"));
                }
                HostRuleEntry::CapabilitiesPanic { meta, .. } => {
                    if let Some(enabled) = enabled
                        && !enabled
                            .iter()
                            .any(|pattern| rule_id_matches(pattern, &meta.id))
                    {
                        continue;
                    }
                    diagnostics.push(capability_collection_error(meta));
                    inputs.push(RulePlanInput {
                        meta: meta.clone(),
                        capabilities: Capabilities::new(),
                        fact_views: Vec::new(),
                    });
                }
                HostRuleEntry::Rule {
                    meta,
                    capabilities,
                    fact_views,
                } => {
                    if let Some(enabled) = enabled
                        && !enabled
                            .iter()
                            .any(|pattern| rule_id_matches(pattern, &meta.id))
                    {
                        continue;
                    }
                    inputs.push(RulePlanInput {
                        meta: meta.clone(),
                        capabilities: *capabilities,
                        fact_views: normalized_fact_views(fact_views),
                    });
                }
            }
        }

        Self {
            rules: inputs,
            diagnostics,
        }
    }

    pub(crate) fn retain_rule_pattern(&mut self, pattern: Option<&str>) {
        let Some(pattern) = pattern else {
            return;
        };
        self.rules
            .retain(|input| rule_id_matches(pattern, &input.meta.id));
    }

    pub(crate) fn exact_rule_ids(&self) -> BTreeSet<String> {
        self.rules
            .iter()
            .map(|input| input.meta.id.clone())
            .collect()
    }

    pub(crate) fn rule_options_from_config(
        &self,
        loaded: &LoadedConfig,
    ) -> BTreeMap<String, RuleOptions> {
        self.rules
            .iter()
            .map(|input| {
                (
                    input.meta.id.clone(),
                    rule_options_from_config(loaded.rule_config(&input.meta.id)),
                )
            })
            .collect()
    }

    pub(crate) fn rule_digest(&self, options: &BTreeMap<String, RuleOptions>) -> String {
        let mut parts = Vec::new();
        let mut rules = self.rules.iter().collect::<Vec<_>>();
        rules.sort_by(|left, right| {
            (
                left.meta.id.as_str(),
                left.meta.description.as_str(),
                left.meta.severity.to_string(),
            )
                .cmp(&(
                    right.meta.id.as_str(),
                    right.meta.description.as_str(),
                    right.meta.severity.to_string(),
                ))
        });

        for input in rules {
            parts.push(format!("rule:{}", input.meta.id));
            parts.push(format!("description:{}", input.meta.description));
            parts.push(format!("severity:{}", input.meta.severity));
            let options_digest = options
                .get(&input.meta.id)
                .map(deterministic_rule_options)
                .unwrap_or_else(|| deterministic_rule_options(&RuleOptions::default()));
            parts.push(format!("options:{options_digest}"));
        }

        let part_refs = parts.iter().map(String::as_str).collect::<Vec<_>>();
        stable_hash(&part_refs)
    }

    pub(crate) fn diagnostics(&self) -> Vec<Diagnostic> {
        self.diagnostics.clone()
    }
}

fn internal_plan_error(rule_id: &str, message: &str) -> Diagnostic {
    Diagnostic::error(
        format!("internal/{rule_id}"),
        "<workspace>",
        TextRange::point(1, 1),
        format!("Rule `{rule_id}` failed: {message}"),
    )
}

fn capability_collection_error(meta: &RuleMeta) -> Diagnostic {
    Diagnostic::error(
        "polint/capability",
        "<workspace>",
        TextRange::point(1, 1),
        format!("Rule `{}` capability collection panicked.", meta.id),
    )
    .with_evidence("rule", meta.id.clone())
    .with_help("Capability declarations must not panic; polint ignored requested capabilities for this rule.")
}

fn capability_diagnostic(capability: &PlannedCapability, rule_id: &str) -> Diagnostic {
    let message = match capability.status {
        CapabilitySupportStatus::Supported => unreachable!("supported capabilities are filtered"),
        CapabilitySupportStatus::Unsupported => format!(
            "Rule `{rule_id}` requested unsupported capability `{}`.",
            capability.capability
        ),
        CapabilitySupportStatus::SetupMissing => format!(
            "Rule `{rule_id}` requested capability `{}`, but required setup is missing.",
            capability.capability
        ),
    };
    let docs_path = capability
        .docs_path
        .as_deref()
        .unwrap_or("docs/facts/capability-plans.md");
    let help = match capability.status {
        CapabilitySupportStatus::Supported => unreachable!("supported capabilities are filtered"),
        CapabilitySupportStatus::Unsupported => format!(
            "Capability `{}` is not currently supported; see {docs_path}.",
            capability.capability
        ),
        CapabilitySupportStatus::SetupMissing => format!(
            "Capability `{}` needs additional local setup before this rule can run; see {docs_path}.",
            capability.capability
        ),
    };

    Diagnostic::error(
        "polint/capability",
        "<workspace>",
        TextRange::point(1, 1),
        message,
    )
    .with_evidence("rule", rule_id.to_string())
    .with_evidence("capability", capability.capability.clone())
    .with_evidence(
        "status",
        capability_status_json(&capability.status).to_string(),
    )
    .with_help(help)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowExecutionMode {
    SerialRules { parallelize_files: bool },
    ParallelRules,
}

fn select_row_execution_mode(
    rules: &[PlannedRule],
    options: &BTreeMap<String, RuleOptions>,
    file_count: usize,
    jobs: usize,
) -> RowExecutionMode {
    if jobs <= 1 || file_count == 0 {
        return RowExecutionMode::SerialRules {
            parallelize_files: false,
        };
    }

    let mut scoped_rules = 0usize;
    let mut scoped_work = 0usize;
    for rule in rules {
        if let Some(rule_options) = options.get(&rule.id) {
            let pattern_count = rule_options.files.len() + rule_options.allow_files.len();
            if pattern_count > 0 {
                scoped_rules += 1;
                scoped_work = scoped_work.saturating_add(file_count.saturating_mul(pattern_count));
            }
        }
    }

    if scoped_rules >= 2 && scoped_work >= PARALLEL_RULE_ROWS_WORK_THRESHOLD {
        RowExecutionMode::ParallelRules
    } else if scoped_rules == 1 && scoped_work >= PARALLEL_SINGLE_RULE_FILES_WORK_THRESHOLD {
        RowExecutionMode::SerialRules {
            parallelize_files: true,
        }
    } else {
        RowExecutionMode::SerialRules {
            parallelize_files: false,
        }
    }
}

struct CapabilityDiagnosticSummary<'a> {
    first_message: &'a str,
    blocking_providers: Vec<&'a str>,
}

struct RowLookup<'a> {
    unsupported_rules: HashSet<&'a str>,
    diagnostics_emitted: HashMap<&'a str, usize>,
    capability_diagnostics: HashMap<&'a str, CapabilityDiagnosticSummary<'a>>,
}

impl<'a> RowLookup<'a> {
    fn new(support_view: &'a CapabilitySupportView, diagnostics: &'a [Diagnostic]) -> Self {
        let mut unsupported_rules = HashSet::default();
        for entry in support_view.entries() {
            if entry.status != CapabilitySupportStatus::Supported {
                for rule_id in &entry.rules {
                    unsupported_rules.insert(rule_id.as_str());
                }
            }
        }

        let mut diagnostics_emitted = HashMap::default();
        let mut capability_diagnostics =
            HashMap::<&'a str, CapabilityDiagnosticSummary<'a>>::default();
        for diagnostic in diagnostics {
            *diagnostics_emitted
                .entry(diagnostic.rule_id.as_str())
                .or_insert(0) += 1;

            if diagnostic.rule_id != "polint/capability" {
                continue;
            }
            for evidence in &diagnostic.evidence {
                if evidence.label != "rule" {
                    continue;
                }
                let summary = capability_diagnostics
                    .entry(evidence.value.as_str())
                    .or_insert_with(|| CapabilityDiagnosticSummary {
                        first_message: diagnostic.message.as_str(),
                        blocking_providers: Vec::new(),
                    });
                for blocker_evidence in &diagnostic.evidence {
                    if blocker_evidence.label == "blockers" {
                        summary.blocking_providers.extend(
                            blocker_evidence
                                .value
                                .split(',')
                                .map(str::trim)
                                .filter(|provider| !provider.is_empty()),
                        );
                    }
                }
            }
        }

        for summary in capability_diagnostics.values_mut() {
            summary.blocking_providers.sort_unstable();
            summary.blocking_providers.dedup();
        }

        Self {
            unsupported_rules,
            diagnostics_emitted,
            capability_diagnostics,
        }
    }
}

fn build_rule_execution_row(
    rule: &PlannedRule,
    options: &BTreeMap<String, RuleOptions>,
    file_paths: &[&str],
    observed_events: &BTreeMap<String, u64>,
    timings: &crate::core::RuleTimings,
    lookup: &RowLookup<'_>,
    parallelize_files: bool,
) -> crate::diagnostics::RuleExecutionRow {
    let capabilities_ok = !lookup.unsupported_rules.contains(rule.id.as_str());
    let planned = capabilities_ok;
    let files_in_scope = match options.get(&rule.id) {
        Some(rule_options) => count_files_in_scope(rule_options, file_paths, parallelize_files),
        None => file_paths.len(),
    };
    let diagnostics_emitted = lookup
        .diagnostics_emitted
        .get(rule.id.as_str())
        .copied()
        .unwrap_or(0);
    let capability_summary = lookup.capability_diagnostics.get(rule.id.as_str());
    let skipped_reason = if planned && capabilities_ok {
        None
    } else {
        capability_summary.map(|summary| summary.first_message.to_string())
    };
    let blocking_providers = capability_summary
        .map(|summary| {
            summary
                .blocking_providers
                .iter()
                .map(|provider| (*provider).to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // A rule blocked at runtime survives capability *planning*, so `planned`
    // alone cannot tell a blocked rule from one that ran and found nothing.
    // The capability diagnostic can.
    let outcome = if capability_summary.is_some() {
        crate::diagnostics::RULE_OUTCOME_CAPABILITY_BLOCKED
    } else if !planned {
        crate::diagnostics::RULE_OUTCOME_NOT_PLANNED
    } else {
        crate::diagnostics::RULE_OUTCOME_ANALYZED
    };
    let elapsed_us = timings
        .get(&rule.id)
        .map(|elapsed| u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
    crate::diagnostics::RuleExecutionRow {
        rule_id: rule.id.clone(),
        planned,
        capabilities_ok,
        files_in_scope,
        diagnostics_emitted,
        skipped_reason,
        outcome: outcome.to_string(),
        blocking_providers,
        observed_events: observed_events.get(&rule.id).copied().unwrap_or_default(),
        elapsed_us,
    }
}

fn count_files_in_scope(
    rule_options: &RuleOptions,
    file_paths: &[&str],
    parallelize_files: bool,
) -> usize {
    if rule_options.files.is_empty() && rule_options.allow_files.is_empty() {
        return file_paths.len();
    }
    let scope = crate::sdk::scope::CompiledRuleScope::globs_from_options(rule_options);
    if parallelize_files {
        file_paths
            .par_chunks(PARALLEL_SCOPE_FILE_CHUNK_SIZE)
            .map(|chunk| {
                chunk
                    .iter()
                    .filter(|path| scope.matches_globs(path))
                    .count()
            })
            .sum()
    } else {
        file_paths
            .iter()
            .filter(|path| scope.matches_globs(path))
            .count()
    }
}

#[cfg(test)]
fn setup_check_message(check: &SetupCheck) -> String {
    match (&check.reason, &check.hint) {
        (Some(reason), Some(hint)) => format!("{reason} {hint}"),
        (Some(reason), None) => reason.clone(),
        (None, Some(hint)) => hint.clone(),
        (None, None) => String::new(),
    }
}

fn rule_options_from_config(config: Option<&RuleConfig>) -> RuleOptions {
    let Some(config) = config else {
        return RuleOptions::default();
    };
    RuleOptions {
        severity: config.severity.as_deref().and_then(parse_severity),
        files: config.files.clone(),
        allow_files: config.allow_files.clone(),
        allow: config.allow.clone(),
        max: config.max,
        deny: config.deny.clone(),
        forbidden_imports: config.forbidden_imports.clone(),
        settings: config.settings.clone(),
    }
}

fn rule_matches_any_file(rule: &PlannedRule, files: &[&SourceFile]) -> bool {
    if rule.files.is_empty() && rule.allow_files.is_empty() {
        return !files.is_empty();
    }
    let scope = crate::sdk::scope::CompiledRuleScope::compile_globs(&rule.files, &rule.allow_files);
    files
        .iter()
        .any(|file| scope.matches_globs(&file.relative_path))
}

fn parse_severity(value: &str) -> Option<Severity> {
    match value {
        "info" => Some(Severity::Info),
        "warn" | "warning" => Some(Severity::Warn),
        "error" => Some(Severity::Error),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct CapabilityAccumulator {
    status: CapabilitySupportStatus,
    rules: BTreeSet<String>,
    reason: Option<String>,
    hint: Option<String>,
    docs_path: Option<String>,
}

fn plan_capabilities(rules: &[PlannedRule]) -> Vec<PlannedCapability> {
    let mut capabilities = BTreeMap::<String, CapabilityAccumulator>::new();
    for rule in rules {
        for requested in &rule.requested_capabilities {
            insert_capability_request(&mut capabilities, requested, &rule.id);
            for dependency in capability_dependencies(requested) {
                insert_capability_request(&mut capabilities, dependency, &rule.id);
            }
        }
    }

    capabilities
        .into_iter()
        .map(|(capability, accumulator)| PlannedCapability {
            capability,
            language: None,
            status: accumulator.status,
            rules: accumulator.rules.into_iter().collect(),
            reason: accumulator.reason,
            hint: accumulator.hint,
            docs_path: accumulator.docs_path,
        })
        .collect()
}

fn insert_capability_request(
    capabilities: &mut BTreeMap<String, CapabilityAccumulator>,
    capability: &str,
    rule_id: &str,
) {
    let entry = capabilities
        .entry(capability.to_string())
        .or_insert_with(|| support_for(capability));
    entry.rules.insert(rule_id.to_string());
}

pub(crate) fn capability_dependencies(capability: &str) -> &'static [&'static str] {
    match capability {
        "calls" | "control_flow" | "dataflow" | "call_graph" => {
            &["resolved_imports", "module_graph", "symbols", "references"]
        }
        "references" => &["symbols"],
        _ => &[],
    }
}

#[rustfmt::skip]
fn support_for(capability: &str) -> CapabilityAccumulator {
    let (status, reason, hint, docs_path) = match capability {
        "syntax" | "imports" | "go_tests" | "branch_obligations" | "file_metrics"
        | "function_metrics" | "complexity_metrics" | "ts_components" | "ts_classes"
        | "string_literals" | "jsx_attributes" | "changeset" => {
            (CapabilitySupportStatus::Supported, None, None, None)
        }
        "resolved_imports" | "module_graph" => (CapabilitySupportStatus::Supported, None, None, None),
        "symbols" | "references" => (CapabilitySupportStatus::Supported, None, None, None),
        "test_suite_metrics" => (
            CapabilitySupportStatus::Unsupported,
            Some("Normalized test suite metrics are not currently supported.".to_string()),
            Some("Use go_tests for current Go test evidence.".to_string()),
            Some("docs/facts/capability-plans.md".to_string()),
        ),
        "events" => (
            CapabilitySupportStatus::Supported,
            None,
            None,
            None,
        ),
        "calls" => (
            CapabilitySupportStatus::Supported,
            None,
            None,
            None,
        ),
        "control_flow" => (
            CapabilitySupportStatus::Supported,
            None,
            None,
            None,
        ),
        "dataflow" => (
            CapabilitySupportStatus::Supported,
            None,
            None,
            None,
        ),
        "call_graph" | "go_types" | "routes" => {
            (CapabilitySupportStatus::Supported, None, None, None)
        }
        "cfg" | "coverage_facts" => (
            CapabilitySupportStatus::Unsupported,
            Some("Capability is not currently supported.".to_string()),
            None,
            Some("docs/facts/capability-plans.md".to_string()),
        ),
        _ => (
            CapabilitySupportStatus::Unsupported,
            Some("Capability is not recognized by this analysis plan schema.".to_string()),
            None,
            Some("docs/facts/capability-plans.md".to_string()),
        ),
    };

    CapabilityAccumulator {
        status,
        rules: BTreeSet::new(),
        reason,
        hint,
        docs_path,
    }
}

fn requested_capabilities(capabilities: Capabilities) -> Vec<String> {
    capabilities.requested_names().map(str::to_string).collect()
}

fn rule_requests_capability(rule: &PlannedRule, capability: &str) -> bool {
    rule.requested_capabilities.iter().any(|requested| {
        requested == capability || capability_dependencies(requested).contains(&capability)
    })
}

fn plan_digest(
    rules: &[PlannedRule],
    capabilities: &[PlannedCapability],
    setup_checks: &[SetupCheck],
    per_point_domain_facts: bool,
) -> String {
    let mut parts = Vec::new();
    parts.push(format!("schema={}", encode_str(ANALYSIS_PLAN_SCHEMA)));
    // Only an internal request sets it, so every other plan keeps the digest it
    // always had.
    if per_point_domain_facts {
        parts.push("domains=per_point".to_string());
    }

    for rule in rules {
        parts.push(format!("rule.id={}", encode_str(&rule.id)));
        parts.push(format!(
            "rule.description={}",
            encode_str(&rule.description)
        ));
        parts.push(format!(
            "rule.severity={}",
            encode_str(&rule.severity.to_string())
        ));
        parts.push(format!("rule.options={}", encode_str(&rule.options_digest)));
        parts.push(format!(
            "rule.capabilities={}",
            encode_str_list(&rule.requested_capabilities)
        ));
        // Only an optional request adds a part, so every other plan keeps the
        // digest it always had.
        if !rule.optional_capabilities.is_empty() {
            parts.push(format!(
                "rule.optional_capabilities={}",
                encode_str_list(&rule.optional_capabilities)
            ));
        }
        if !rule.fact_views.is_empty() {
            parts.push(format!(
                "rule.fact_views={}",
                encode_str_list(&rule.fact_views)
            ));
        }
    }

    for capability in capabilities {
        parts.push(format!(
            "capability.name={}",
            encode_str(&capability.capability)
        ));
        parts.push(format!(
            "capability.language={}",
            encode_optional_language(capability.language)
        ));
        parts.push(format!(
            "capability.status={}",
            encode_str(capability_status_name(&capability.status))
        ));
        parts.push(format!(
            "capability.rules={}",
            encode_str_list(&capability.rules)
        ));
        push_policy_query_digest_parts(&mut parts, capability);
    }

    for check in setup_checks {
        parts.push(format!("setup.id={}", encode_str(&check.id)));
        parts.push(format!("setup.status={}", encode_str(&check.status)));
        parts.push(format!(
            "setup.capability={}",
            encode_str(&check.capability)
        ));
        parts.push(format!(
            "setup.language={}",
            encode_optional_language(check.language)
        ));
    }

    let part_refs = parts.iter().map(String::as_str).collect::<Vec<_>>();
    stable_hash(&part_refs)
}

fn push_policy_query_digest_parts(parts: &mut Vec<String>, capability: &PlannedCapability) {
    if let Some(version) = policy_query_version_for_capability(&capability.capability) {
        parts.push(format!(
            "capability.policy_query_version.{}={}",
            encode_str(&capability.capability),
            encode_str(version)
        ));
    }
}

fn policy_query_version_for_capability(capability: &str) -> Option<&'static str> {
    match capability {
        "events" | "calls" | "control_flow" | "dataflow" => Some(POLICY_QUERY_VERSION),
        _ => None,
    }
}

fn encode_str(value: &str) -> String {
    format!("{}:{value}", value.len())
}

fn encode_str_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| encode_str(value))
        .collect::<Vec<_>>()
        .join("|")
}

fn encode_optional_language(language: Option<Language>) -> String {
    language.map(language_name).unwrap_or("none").to_string()
}

fn language_name(language: Language) -> &'static str {
    match language {
        Language::Go => "go",
        Language::TypeScript => "typescript",
        Language::Tsx => "tsx",
        Language::JavaScript => "javascript",
        Language::Jsx => "jsx",
        Language::Unknown => "unknown",
        _ => "unknown",
    }
}

fn capability_status_name(status: &CapabilitySupportStatus) -> &'static str {
    match status {
        CapabilitySupportStatus::Supported => "Supported",
        CapabilitySupportStatus::Unsupported => "Unsupported",
        CapabilitySupportStatus::SetupMissing => "SetupMissing",
    }
}

fn capability_status_json(status: &CapabilitySupportStatus) -> &'static str {
    match status {
        CapabilitySupportStatus::Supported => "supported",
        CapabilitySupportStatus::Unsupported => "unsupported",
        CapabilitySupportStatus::SetupMissing => "setup_missing",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        Capabilities, Rule, RuleKind, RuleMeta, RuleOptions, run_rules_with_capability_support,
    };
    use crate::diagnostics::{Severity, TextRange as DiagnosticRange};
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Clone, Copy)]
    struct PlanRule {
        id: &'static str,
        description: &'static str,
        severity: Severity,
        capabilities: Capabilities,
        behavior: PlanRuleBehavior,
    }

    #[derive(Clone, Copy)]
    enum PlanRuleBehavior {
        Normal,
        MetaPanic,
        CapabilitiesPanic,
    }

    impl PlanRule {
        fn into_rule(self) -> Rule {
            let meta_rule = self;
            let capabilities_rule = self;
            Rule::from_parts(
                move || meta_rule.meta(),
                move || capabilities_rule.capabilities(),
                |_db, _ctx| Ok(()),
            )
        }

        fn meta(self) -> RuleMeta {
            if matches!(self.behavior, PlanRuleBehavior::MetaPanic) {
                panic!("intentional plan-time metadata panic");
            }

            RuleMeta {
                id: self.id.to_string(),
                description: self.description.to_string(),
                severity: self.severity,
                kind: RuleKind::Check,
            }
        }

        fn capabilities(self) -> Capabilities {
            if matches!(self.behavior, PlanRuleBehavior::CapabilitiesPanic) {
                panic!("intentional plan-time capability panic");
            }

            self.capabilities
        }
    }

    fn rule(
        id: &'static str,
        description: &'static str,
        severity: Severity,
        capabilities: Capabilities,
    ) -> Rule {
        PlanRule {
            id,
            description,
            severity,
            capabilities,
            behavior: PlanRuleBehavior::Normal,
        }
        .into_rule()
    }

    fn rule_with_behavior(
        id: &'static str,
        description: &'static str,
        severity: Severity,
        capabilities: Capabilities,
        behavior: PlanRuleBehavior,
    ) -> Rule {
        PlanRule {
            id,
            description,
            severity,
            capabilities,
            behavior,
        }
        .into_rule()
    }

    #[test]
    fn analysis_plan_schema_is_versioned() {
        assert_eq!(ANALYSIS_PLAN_SCHEMA, "analysis-plan-v1");

        let plan = AnalysisPlan::empty();
        assert!(plan.rules().is_empty());
        assert!(plan.capabilities().is_empty());
        assert!(plan.setup_checks().is_empty());
    }

    #[test]
    fn analysis_plan_merges_enabled_rule_capabilities_deterministically() {
        let first_rules = vec![
            rule(
                "local/zeta",
                "Zeta rule",
                Severity::Warn,
                Capabilities::new().imports().cfg(),
            ),
            rule(
                "local/alpha",
                "Alpha rule",
                Severity::Error,
                Capabilities::new().syntax().imports(),
            ),
        ];
        let second_rules = vec![first_rules[1].clone(), first_rules[0].clone()];
        let enabled = BTreeSet::from(["local/*".to_string()]);
        let mut options = BTreeMap::new();
        options.insert(
            "local/alpha".to_string(),
            RuleOptions {
                max: Some(3),
                ..RuleOptions::default()
            },
        );

        let first = AnalysisPlan::from_rules(&first_rules, Some(&enabled), &options);
        let second = AnalysisPlan::from_rules(&second_rules, Some(&enabled), &options);

        assert_eq!(first.digest(), second.digest());
        assert_eq!(
            first
                .rules()
                .iter()
                .map(|rule| rule.id.as_str())
                .collect::<Vec<_>>(),
            vec!["local/alpha", "local/zeta"]
        );
        assert_eq!(
            first
                .capabilities()
                .iter()
                .map(|capability| capability.capability.as_str())
                .collect::<Vec<_>>(),
            vec!["cfg", "imports", "syntax"]
        );
    }

    #[test]
    fn analysis_plan_uses_run_rules_enabled_filter_semantics() {
        let rules = vec![
            rule(
                "local/selected",
                "Selected rule",
                Severity::Warn,
                Capabilities::new().imports(),
            ),
            rule(
                "other/skipped",
                "Skipped rule",
                Severity::Warn,
                Capabilities::new().cfg(),
            ),
        ];
        let enabled = BTreeSet::from(["local/*".to_string()]);

        let plan = AnalysisPlan::from_rules(&rules, Some(&enabled), &BTreeMap::new());

        assert_eq!(plan.rules().len(), 1);
        assert_eq!(plan.rules()[0].id, "local/selected");
        assert!(plan.diagnostics().is_empty());
    }

    #[test]
    fn rule_plan_inputs_can_be_narrowed_by_only_rule_pattern() {
        let rules = vec![
            rule(
                "local/selected",
                "Selected rule",
                Severity::Warn,
                Capabilities::new().imports(),
            ),
            rule(
                "local/skipped",
                "Skipped rule",
                Severity::Warn,
                Capabilities::new().cfg(),
            ),
        ];
        let enabled = BTreeSet::from(["local/*".to_string()]);
        let mut inputs = RulePlanInputs::collect(&rules, Some(&enabled));

        inputs.retain_rule_pattern(Some("local/selected"));

        assert_eq!(
            inputs.exact_rule_ids(),
            BTreeSet::from(["local/selected".to_string()])
        );
        let plan = AnalysisPlan::from_inputs(&inputs, &BTreeMap::new());
        assert_eq!(plan.rules().len(), 1);
        assert_eq!(plan.rules()[0].id, "local/selected");
        assert_eq!(
            plan.capabilities()
                .iter()
                .map(|capability| capability.capability.as_str())
                .collect::<Vec<_>>(),
            vec!["imports"]
        );
    }

    #[test]
    fn analysis_plan_reports_reserved_capabilities_as_diagnostics() {
        let rules = vec![rule(
            "local/needs-metrics",
            "Needs metrics",
            Severity::Warn,
            Capabilities::new().test_suite_metrics().cfg().dataflow(),
        )];

        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());
        let diagnostics = plan.diagnostics();

        assert_eq!(
            plan.support_view().status_for("test_suite_metrics"),
            Some(crate::core::CapabilitySupportStatus::Unsupported)
        );
        assert!(diagnostics.iter().any(|diagnostic| {
            diagnostic.rule_id == "polint/capability"
                && diagnostic.file == "<workspace>"
                && diagnostic.range == DiagnosticRange::point(1, 1)
                && diagnostic
                    .message
                    .contains("Rule `local/needs-metrics` requested unsupported capability `cfg`.")
                && diagnostic
                    .help
                    .as_deref()
                    .is_some_and(|help| help.contains("docs/facts/capability-plans.md"))
                && diagnostic.evidence.iter().any(|evidence| {
                    evidence.label == "rule" && evidence.value == "local/needs-metrics"
                })
                && diagnostic
                    .evidence
                    .iter()
                    .any(|evidence| evidence.label == "capability" && evidence.value == "cfg")
        }));
        assert!(plan.support_view().entries().iter().any(|entry| {
            entry.capability == "test_suite_metrics"
                && entry
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains("Use go_tests for current Go test evidence"))
        }));
        assert_eq!(
            plan.support_view().status_for("dataflow"),
            Some(crate::core::CapabilitySupportStatus::Supported)
        );
    }

    #[test]
    fn reserved_capabilities_remain_unsupported() {
        let accumulator = support_for("cfg");

        assert_eq!(accumulator.status, CapabilitySupportStatus::Unsupported);
        assert_eq!(
            accumulator.reason.as_deref(),
            Some("Capability is not currently supported.")
        );
        assert_eq!(
            accumulator.docs_path.as_deref(),
            Some("docs/facts/capability-plans.md")
        );

        let plan = AnalysisPlan::from_capability_names_for_test(&["cfg"]);
        let capability = plan
            .capabilities()
            .iter()
            .find(|capability| capability.capability == "cfg")
            .unwrap_or_else(|| panic!("expected cfg capability row: {plan:#?}"));
        assert_eq!(capability.status, CapabilitySupportStatus::Unsupported);
        assert_eq!(
            capability.reason.as_deref(),
            Some("Capability is not currently supported.")
        );
        assert_eq!(
            capability.docs_path.as_deref(),
            Some("docs/facts/capability-plans.md")
        );
    }

    #[test]
    fn policy_capabilities_report_phase_support_boundaries() {
        let plan = AnalysisPlan::from_capability_names_for_test(&[
            "events",
            "calls",
            "control_flow",
            "dataflow",
        ]);

        for capability in [
            "calls",
            "control_flow",
            "dataflow",
            "events",
            "module_graph",
            "references",
            "resolved_imports",
            "symbols",
        ] {
            let planned = plan
                .capabilities()
                .iter()
                .find(|planned| planned.capability == capability)
                .unwrap_or_else(|| panic!("missing planned capability {capability}: {plan:#?}"));
            assert_eq!(planned.status, CapabilitySupportStatus::Supported);
            assert_eq!(planned.docs_path.as_deref(), None);
            assert_eq!(
                planned.rules,
                vec!["test/requested-capabilities".to_string()]
            );
        }

        let events_only = AnalysisPlan::from_capability_names_for_test(&["events"]);
        assert_eq!(
            events_only
                .capabilities()
                .iter()
                .map(|planned| planned.capability.as_str())
                .collect::<Vec<_>>(),
            vec!["events"],
            "events-only rules should stay on the lightweight syntax path"
        );

        let control_flow_only = AnalysisPlan::from_capability_names_for_test(&["control_flow"]);
        assert_eq!(
            control_flow_only
                .capabilities()
                .iter()
                .map(|planned| planned.capability.as_str())
                .collect::<Vec<_>>(),
            vec![
                "control_flow",
                "module_graph",
                "references",
                "resolved_imports",
                "symbols",
            ],
            "control-flow rules need the same graph prerequisites as call rules"
        );

        let diagnostics = plan.diagnostics();
        for capability in ["events", "calls", "control_flow", "dataflow"] {
            assert!(
                diagnostics.iter().all(|diagnostic| {
                    !diagnostic.evidence.iter().any(|evidence| {
                        evidence.label == "capability" && evidence.value == capability
                    })
                }),
                "supported capability {capability} should not emit diagnostics: {diagnostics:#?}"
            );
        }
    }

    #[test]
    fn policy_capability_dependencies_match_rules_for_setup_gates() {
        let rules = vec![rule(
            "local/no-secret-flow",
            "No secret flow",
            Severity::Error,
            Capabilities::new().dataflow(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());
        let file = SourceFile::new(
            crate::core::FileId::from_raw(0),
            "src/app.go".into(),
            "src/app.go".to_string(),
            Language::Go,
            "".into(),
            "hash".to_string(),
        );
        let files = [&file];

        assert_eq!(
            plan.rules_for_capability_matching_files("references", &files),
            vec!["local/no-secret-flow".to_string()]
        );
    }

    #[test]
    fn policy_query_version_digest_parts_apply_only_to_policy_capabilities() {
        for capability in ["events", "calls", "control_flow", "dataflow"] {
            assert_eq!(
                policy_query_version_for_capability(capability),
                Some(POLICY_QUERY_VERSION)
            );
        }
        for capability in ["resolved_imports", "symbols", "cfg", "call_graph"] {
            assert_eq!(policy_query_version_for_capability(capability), None);
        }

        let mut parts = Vec::new();
        push_policy_query_digest_parts(
            &mut parts,
            &PlannedCapability {
                capability: "dataflow".to_string(),
                language: None,
                status: CapabilitySupportStatus::Supported,
                rules: vec!["local/rule".to_string()],
                reason: None,
                hint: None,
                docs_path: None,
            },
        );

        assert_eq!(parts.len(), 1);
        assert!(parts[0].contains("capability.policy_query_version."));
        assert!(parts[0].contains(POLICY_QUERY_VERSION));
    }

    #[test]
    fn analysis_plan_supports_derived_metric_capabilities() {
        let rules = vec![rule(
            "local/quality-score",
            "Quality score",
            Severity::Warn,
            Capabilities::new()
                .file_metrics()
                .function_metrics()
                .complexity_metrics(),
        )];

        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());

        assert!(plan.diagnostics().is_empty());
        assert_eq!(
            plan.capabilities()
                .iter()
                .map(|capability| (capability.capability.as_str(), capability.status.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("complexity_metrics", CapabilitySupportStatus::Supported),
                ("file_metrics", CapabilitySupportStatus::Supported),
                ("function_metrics", CapabilitySupportStatus::Supported),
            ]
        );
        assert!(plan.requests_any_capability(&["function_metrics"]));
    }

    #[test]
    fn analysis_plan_supports_module_relationship_capabilities() {
        let plan =
            AnalysisPlan::from_capability_names_for_test(&["resolved_imports", "module_graph"]);
        let capabilities = plan.capabilities();

        assert_eq!(
            capabilities
                .iter()
                .map(|capability| capability.capability.as_str())
                .collect::<Vec<_>>(),
            vec!["module_graph", "resolved_imports"]
        );

        for capability in capabilities {
            assert_eq!(
                capability.status,
                crate::core::CapabilitySupportStatus::Supported
            );
            assert_eq!(capability.reason, None);
            assert_eq!(capability.hint, None);
            assert_eq!(capability.docs_path, None);
        }

        assert_eq!(
            plan.support_view().status_for("resolved_imports"),
            Some(crate::core::CapabilitySupportStatus::Supported)
        );
        assert_eq!(
            plan.support_view().status_for("module_graph"),
            Some(crate::core::CapabilitySupportStatus::Supported)
        );
        assert!(plan.diagnostics().is_empty());
    }

    #[test]
    fn analysis_plan_supports_symbol_capabilities() {
        let plan = AnalysisPlan::from_capability_names_for_test(&["symbols", "references"]);
        let capabilities = plan.capabilities();

        assert_eq!(
            capabilities
                .iter()
                .map(|capability| capability.capability.as_str())
                .collect::<Vec<_>>(),
            vec!["references", "symbols"]
        );

        for capability in capabilities {
            assert_eq!(
                capability.status,
                crate::core::CapabilitySupportStatus::Supported
            );
            assert_eq!(capability.reason, None);
            assert_eq!(capability.hint, None);
            assert_eq!(capability.docs_path, None);
        }

        assert_eq!(
            plan.support_view().status_for("symbols"),
            Some(crate::core::CapabilitySupportStatus::Supported)
        );
        assert_eq!(
            plan.support_view().status_for("references"),
            Some(crate::core::CapabilitySupportStatus::Supported)
        );
        assert!(plan.diagnostics().is_empty());

        let report = plan.explain_report();
        assert!(report.capabilities.iter().any(|capability| {
            capability.name == "symbols" && capability.status == "supported"
        }));
        assert!(report.capabilities.iter().any(|capability| {
            capability.name == "references" && capability.status == "supported"
        }));
    }

    #[test]
    fn references_capability_requires_symbol_identity() {
        let capabilities = Capabilities::new().references();
        assert!(capabilities.references);
        assert!(capabilities.symbols);
        assert_eq!(
            capabilities.requested_names().collect::<Vec<_>>(),
            vec!["symbols", "references"]
        );

        let rules = vec![rule(
            "local/needs-references",
            "Needs references",
            Severity::Warn,
            capabilities,
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());

        assert_eq!(
            plan.rules()[0].requested_capabilities,
            vec!["symbols".to_string(), "references".to_string()]
        );
        assert_eq!(
            plan.capabilities()
                .iter()
                .map(|capability| (capability.capability.as_str(), capability.status.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("references", CapabilitySupportStatus::Supported),
                ("symbols", CapabilitySupportStatus::Supported),
            ]
        );

        let symbols_only = AnalysisPlan::from_rules(
            &[rule(
                "local/needs-references",
                "Needs references",
                Severity::Warn,
                Capabilities::new().symbols(),
            )],
            None,
            &BTreeMap::new(),
        );
        assert_ne!(
            plan.digest(),
            symbols_only.digest(),
            "references must add symbol identity plus reference facts to the plan digest"
        );
    }

    #[test]
    fn analysis_plan_reports_setup_missing_capabilities_as_diagnostics() {
        let plan = AnalysisPlan::finish(
            vec![PlannedRule {
                id: "local/needs-coverage".to_string(),
                description: "Needs coverage".to_string(),
                severity: Severity::Warn,
                requested_capabilities: vec!["coverage_facts".to_string()],
                optional_capabilities: Vec::new(),
                fact_views: Vec::new(),
                files: Vec::new(),
                allow_files: Vec::new(),
                options_digest: "options".to_string(),
            }],
            vec![PlannedCapability {
                capability: "coverage_facts".to_string(),
                language: None,
                status: crate::core::CapabilitySupportStatus::SetupMissing,
                rules: vec!["local/needs-coverage".to_string()],
                reason: Some("Coverage report was not configured.".to_string()),
                hint: Some("Set coverage report paths in .polint.toml.".to_string()),
                docs_path: Some("docs/facts/capability-plans.md".to_string()),
            }],
            Vec::new(),
        );

        let diagnostics = plan.diagnostics();

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].rule_id, "polint/capability");
        assert!(diagnostics[0].message.contains("required setup is missing"));
        assert!(
            diagnostics[0]
                .evidence
                .iter()
                .any(|evidence| evidence.label == "status" && evidence.value == "setup_missing")
        );
        assert!(
            diagnostics[0]
                .help
                .as_deref()
                .is_some_and(|help| help.contains("docs/facts/capability-plans.md"))
        );
    }

    #[test]
    fn analysis_plan_explain_report_json_fields() {
        let rules = vec![
            rule(
                "local/needs-cfg",
                "Needs CFG",
                Severity::Warn,
                Capabilities::new().cfg(),
            ),
            rule(
                "local/needs-imports",
                "Needs imports",
                Severity::Error,
                Capabilities::new().imports(),
            ),
        ];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());

        let value = serde_json::to_value(plan.explain_report()).unwrap();

        assert_eq!(value["schema"], "analysis-plan-v1");
        assert_eq!(value["digest"], plan.digest());
        assert_eq!(value["rules"][0]["id"], "local/needs-cfg");
        assert_eq!(value["rules"][0]["description"], "Needs CFG");
        assert_eq!(value["rules"][0]["severity"], "warn");
        assert_eq!(
            value["rules"][0]["capabilities"],
            serde_json::json!(["cfg"])
        );
        assert_eq!(value["capabilities"][0]["name"], "cfg");
        assert_eq!(value["capabilities"][0]["status"], "unsupported");
        assert_eq!(
            value["capabilities"][0]["rules"],
            serde_json::json!(["local/needs-cfg"])
        );
        assert_eq!(value["setup_checks"], serde_json::json!([]));
    }

    #[test]
    fn analysis_plan_explain_report_human_sections() {
        let rules = vec![rule(
            "local/needs-imports",
            "Needs imports",
            Severity::Warn,
            Capabilities::new().imports(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());

        let human = plan.explain_report().to_human();

        assert!(human.contains("Analysis plan"));
        assert!(human.contains("Digest: "));
        assert!(human.contains("Rules"));
        assert!(human.contains("local/needs-imports"));
        assert!(human.contains("Capabilities"));
        assert!(human.contains("imports"));
        assert!(human.contains("Setup checks"));
    }

    #[test]
    fn analysis_plan_contains_rule_metadata_and_capability_panics() {
        let rules = vec![
            rule_with_behavior(
                "local/meta-panic",
                "Metadata panic",
                Severity::Warn,
                Capabilities::new().syntax(),
                PlanRuleBehavior::MetaPanic,
            ),
            rule_with_behavior(
                "local/capability-panic",
                "Capability panic",
                Severity::Error,
                Capabilities::new().imports(),
                PlanRuleBehavior::CapabilitiesPanic,
            ),
        ];

        let inputs = RulePlanInputs::collect(&rules, None);
        let plan = AnalysisPlan::from_inputs(&inputs, &BTreeMap::new());
        let mut diagnostics = inputs.diagnostics();
        diagnostics.extend(plan.diagnostics());

        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.rule_id == "internal/unknown"
                    && diagnostic.file == "<workspace>"
                    && diagnostic.message.contains("rule metadata panicked")
            }),
            "{diagnostics:#?}"
        );
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.rule_id == "polint/capability"
                    && diagnostic.file == "<workspace>"
                    && diagnostic
                        .message
                        .contains("Rule `local/capability-panic` capability collection panicked")
            }),
            "{diagnostics:#?}"
        );
    }

    fn parity_rules() -> Vec<Rule> {
        vec![
            rule(
                "local/imports",
                "Imports and control flow",
                Severity::Warn,
                Capabilities::new().imports().cfg(),
            ),
            rule(
                "other/optional",
                "Optional call graph",
                Severity::Error,
                Capabilities::new()
                    .syntax()
                    .call_graph_optional()
                    .routes_optional(),
            ),
            rule_with_behavior(
                "local/meta-panic",
                "Metadata panic",
                Severity::Warn,
                Capabilities::new().syntax(),
                PlanRuleBehavior::MetaPanic,
            ),
            rule_with_behavior(
                "local/capability-panic",
                "Capability panic",
                Severity::Error,
                Capabilities::new().symbols(),
                PlanRuleBehavior::CapabilitiesPanic,
            ),
            rule(
                "local/references",
                "References",
                Severity::Warn,
                Capabilities::new().references().file_metrics(),
            ),
        ]
    }

    /// A thin-SDK host reports its rules as `HostInfo` entries, which the
    /// engine reads back from JSON and plans from. Every enabled filter must
    /// give the same plan inputs, plan and diagnostics as planning the rules
    /// in-process.
    #[test]
    fn host_rule_entries_plan_exactly_like_in_process_rules() {
        use crate::snapshot_protocol::{HostExecutionMode, HostInfo};

        let rules = parity_rules();
        let wire = serde_json::to_vec(&HostInfo::collect(&rules, HostExecutionMode::ThinSdk))
            .expect("encode host info");
        let host_info: HostInfo = serde_json::from_slice(&wire).expect("decode host info");
        let options = BTreeMap::from([(
            "local/references".to_string(),
            RuleOptions {
                severity: Some(Severity::Error),
                ..RuleOptions::default()
            },
        )]);

        let filters: Vec<Option<BTreeSet<String>>> = vec![
            None,
            Some(BTreeSet::new()),
            Some(BTreeSet::from(["local/*".to_string()])),
            Some(BTreeSet::from(["other/optional".to_string()])),
            Some(BTreeSet::from(["local/capability-panic".to_string()])),
            Some(BTreeSet::from([
                "local/imports".to_string(),
                "local/meta-panic".to_string(),
            ])),
        ];
        for enabled in &filters {
            let in_process = RulePlanInputs::collect(&rules, enabled.as_ref());
            let from_host =
                RulePlanInputs::collect_host_rules(&host_info.entries, enabled.as_ref());

            assert_eq!(
                format!("{from_host:?}"),
                format!("{in_process:?}"),
                "plan inputs for {enabled:?}"
            );
            assert_eq!(
                from_host.diagnostics(),
                in_process.diagnostics(),
                "{enabled:?}"
            );
            assert_eq!(
                from_host.exact_rule_ids(),
                in_process.exact_rule_ids(),
                "{enabled:?}"
            );
            assert_eq!(
                from_host.rule_digest(&options),
                in_process.rule_digest(&options),
                "{enabled:?}"
            );
            let plan = AnalysisPlan::from_inputs(&in_process, &options);
            assert_eq!(
                AnalysisPlan::from_inputs(&from_host, &options),
                plan,
                "{enabled:?}"
            );
            let capability_panic_enabled = enabled.as_ref().is_none_or(|filter| {
                filter
                    .iter()
                    .any(|pattern| rule_id_matches(pattern, "local/capability-panic"))
            });
            let rule_ids: Vec<String> = from_host
                .diagnostics()
                .into_iter()
                .map(|diagnostic| diagnostic.rule_id)
                .collect();
            let mut expected = vec!["internal/unknown".to_string()];
            if capability_panic_enabled {
                expected.push("polint/capability".to_string());
            }
            assert_eq!(
                rule_ids, expected,
                "a metadata panic is reported under every filter; a capability panic only when its rule is enabled ({enabled:?})"
            );
        }

        let unfiltered = RulePlanInputs::collect_host_rules(&host_info.entries, None);
        assert_eq!(
            unfiltered.exact_rule_ids(),
            BTreeSet::from([
                "local/capability-panic".to_string(),
                "local/imports".to_string(),
                "local/references".to_string(),
                "other/optional".to_string(),
            ])
        );
    }

    #[test]
    fn analysis_plan_support_view_is_passed_to_rules() {
        let db = crate::core::AnalysisDb::new();
        let rules = vec![rule(
            "local/reader",
            "Reader",
            Severity::Warn,
            Capabilities::new().imports(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());

        let diagnostics = run_rules_with_capability_support(
            &db,
            &rules,
            &BTreeMap::new(),
            None,
            false,
            plan.support_view(),
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn a_rule_that_matches_nothing_appears_in_the_summary() {
        let rules = vec![rule(
            "local/silent",
            "Never matches",
            Severity::Warn,
            Capabilities::new().imports(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());
        let diagnostics = plan.diagnostics();
        let rows = plan.rule_execution_rows(
            &BTreeMap::new(),
            &["src/a.ts", "src/b.ts"],
            &diagnostics,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        let row = rows
            .iter()
            .find(|row| row.rule_id == "local/silent")
            .expect("silent rule row");
        assert!(row.planned);
        assert!(row.capabilities_ok);
        assert!(row.files_in_scope > 0);
        assert_eq!(row.diagnostics_emitted, 0);
        assert_eq!(row.skipped_reason, None);
    }

    #[test]
    fn a_rule_that_matched_nothing_reports_zero_observed_events_and_an_analyzed_outcome() {
        let rules = vec![rule(
            "local/silent",
            "Never matches",
            Severity::Warn,
            Capabilities::new().imports(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());
        let observed = BTreeMap::from([("local/silent".to_string(), 0)]);

        let rows = plan.rule_execution_rows(
            &BTreeMap::new(),
            &["src/a.ts"],
            &[],
            &observed,
            &BTreeMap::new(),
        );
        let row = rows
            .iter()
            .find(|row| row.rule_id == "local/silent")
            .expect("silent rule row");

        assert_eq!(row.outcome, crate::diagnostics::RULE_OUTCOME_ANALYZED);
        assert_eq!(row.observed_events, 0);
        assert!(row.blocking_providers.is_empty());
    }

    #[test]
    fn a_rule_that_examined_operations_reports_them() {
        let rules = vec![rule(
            "local/busy",
            "Examines operations",
            Severity::Warn,
            Capabilities::new().imports(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());
        let observed = BTreeMap::from([("local/busy".to_string(), 13)]);

        let rows = plan.rule_execution_rows(
            &BTreeMap::new(),
            &["src/a.ts"],
            &[],
            &observed,
            &BTreeMap::new(),
        );

        assert_eq!(rows[0].observed_events, 13);
    }

    #[test]
    fn a_runtime_blocked_rule_names_the_providers_that_blocked_it() {
        let rules = vec![rule(
            "local/blocked",
            "Blocked at runtime",
            Severity::Warn,
            Capabilities::new().imports(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());
        let diagnostics = vec![
            Diagnostic::error(
                "polint/capability",
                "<workspace>",
                crate::diagnostics::TextRange::point(1, 1),
                "Rule `local/blocked` requested capability `control_flow`, but provider closure did not succeed.",
            )
            .with_evidence("rule", "local/blocked")
            .with_evidence("blockers", "polint.go.semantic,polint.refined_calls"),
        ];

        let rows = plan.rule_execution_rows(
            &BTreeMap::new(),
            &["src/a.ts"],
            &diagnostics,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );

        assert_eq!(
            rows[0].outcome,
            crate::diagnostics::RULE_OUTCOME_CAPABILITY_BLOCKED
        );
        assert_eq!(
            rows[0].blocking_providers,
            vec![
                "polint.go.semantic".to_string(),
                "polint.refined_calls".to_string()
            ]
        );
    }

    #[test]
    fn budget_rows_come_from_the_diagnostics_that_reported_them() {
        let diagnostics = vec![
            Diagnostic::warning(
                "polint/resource-budget",
                "<workspace>",
                crate::diagnostics::TextRange::point(1, 1),
                "control-flow dominance materialisation bounded",
            )
            .with_evidence(
                crate::diagnostics::BUDGET_EVIDENCE_LABEL,
                "cfg_dominance_pairs",
            )
            .with_evidence(crate::diagnostics::BUDGET_STATUS_EVIDENCE_LABEL, "exceeded"),
            Diagnostic::warning(
                "polint/internal",
                "<workspace>",
                crate::diagnostics::TextRange::point(1, 1),
                "not a budget",
            ),
        ];

        let rows = crate::diagnostics::RunSummary::budget_rows(&diagnostics);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].budget, "cfg_dominance_pairs");
        assert_eq!(rows[0].status, "exceeded");
        assert_eq!(rows[0].reported_by, "polint/resource-budget");
    }

    #[test]
    fn a_run_without_budget_trips_reports_no_budget_rows() {
        assert!(crate::diagnostics::RunSummary::budget_rows(&[]).is_empty());
    }

    #[test]
    fn a_rule_dropped_by_capability_planning_reports_why() {
        let rules = vec![rule(
            "local/needs-cfg",
            "Needs cfg",
            Severity::Warn,
            Capabilities::new().cfg(),
        )];
        let plan = AnalysisPlan::from_rules(&rules, None, &BTreeMap::new());
        let diagnostics = plan.diagnostics();
        let rows = plan.rule_execution_rows(
            &BTreeMap::new(),
            &["src/a.ts"],
            &diagnostics,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        let row = rows
            .iter()
            .find(|row| row.rule_id == "local/needs-cfg")
            .expect("capability-dropped row");
        assert!(!row.planned);
        assert!(!row.capabilities_ok);
        assert_eq!(row.diagnostics_emitted, 0);
        let reason = row.skipped_reason.as_deref().expect("skipped_reason");
        assert!(!reason.is_empty());
        assert!(reason.contains("unsupported capability `cfg`"), "{reason}");
    }

    #[test]
    fn a_rule_whose_scope_excludes_everything_reports_zero_files() {
        let rules = vec![rule(
            "local/scoped",
            "Scoped away",
            Severity::Warn,
            Capabilities::new().imports(),
        )];
        let mut options = BTreeMap::new();
        options.insert(
            "local/scoped".to_string(),
            RuleOptions {
                files: vec!["does-not-exist/**".to_string()],
                ..RuleOptions::default()
            },
        );
        let plan = AnalysisPlan::from_rules(&rules, None, &options);
        let diagnostics = plan.diagnostics();
        let rows = plan.rule_execution_rows(
            &options,
            &["src/a.ts", "src/b.ts"],
            &diagnostics,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        let row = rows
            .iter()
            .find(|row| row.rule_id == "local/scoped")
            .expect("scoped rule row");
        assert_eq!(row.files_in_scope, 0);
        assert!(row.planned);
        assert!(row.capabilities_ok);
        assert_eq!(row.diagnostics_emitted, 0);
    }

    fn planned_rule(id: &str) -> PlannedRule {
        PlannedRule {
            id: id.to_string(),
            description: format!("Rule {id}"),
            severity: Severity::Warn,
            requested_capabilities: vec!["imports".to_string()],
            optional_capabilities: Vec::new(),
            fact_views: Vec::new(),
            files: Vec::new(),
            allow_files: Vec::new(),
            options_digest: "options".to_string(),
        }
    }

    #[test]
    fn rule_execution_rows_parallel_matches_serial_and_preserves_rule_order() {
        let mut planned_rules = vec![
            planned_rule("local/zeta"),
            planned_rule("local/alpha"),
            planned_rule("local/runtime-blocked"),
            planned_rule("local/unsupported-with-diag"),
            planned_rule("local/unsupported-no-diag"),
            planned_rule("local/unscoped"),
            planned_rule("local/dot-slash"),
            planned_rule("local/invalid-glob"),
            planned_rule("local/utf8-bytes"),
            planned_rule("local/allow-ignored"),
        ];
        for idx in 0..8 {
            planned_rules.push(planned_rule(&format!("local/extra-{idx:02}")));
        }

        let plan = AnalysisPlan::finish(
            planned_rules,
            vec![
                PlannedCapability {
                    capability: "imports".to_string(),
                    language: None,
                    status: CapabilitySupportStatus::Supported,
                    rules: vec!["local/zeta".to_string(), "local/alpha".to_string()],
                    reason: None,
                    hint: None,
                    docs_path: None,
                },
                PlannedCapability {
                    capability: "cfg".to_string(),
                    language: None,
                    status: CapabilitySupportStatus::Unsupported,
                    rules: vec![
                        "local/unsupported-with-diag".to_string(),
                        "local/unsupported-no-diag".to_string(),
                    ],
                    reason: Some("Unsupported".to_string()),
                    hint: None,
                    docs_path: None,
                },
            ],
            Vec::new(),
        );

        let mut options = BTreeMap::new();
        options.insert(
            "local/zeta".to_string(),
            RuleOptions {
                files: vec!["cmd/**/*.go".to_string()],
                allow_files: vec!["cmd/mod_00*.go".to_string()],
                ..RuleOptions::default()
            },
        );
        options.insert(
            "local/alpha".to_string(),
            RuleOptions {
                files: vec!["src/**/*.ts".to_string()],
                allow_files: vec!["**/skip.ts".to_string()],
                ..RuleOptions::default()
            },
        );
        options.insert(
            "local/dot-slash".to_string(),
            RuleOptions {
                files: vec!["./src/**/*.ts".to_string()],
                allow_files: vec!["./src/nested/skip.ts".to_string()],
                ..RuleOptions::default()
            },
        );
        options.insert(
            "local/invalid-glob".to_string(),
            RuleOptions {
                files: vec!["*[unclosed*".to_string()],
                ..RuleOptions::default()
            },
        );
        options.insert(
            "local/utf8-bytes".to_string(),
            RuleOptions {
                // `??` matches two UTF-8 bytes (`é`), not 1-byte `a` or 3-byte `日`.
                files: vec!["src/??.ts".to_string()],
                ..RuleOptions::default()
            },
        );
        options.insert(
            "local/allow-ignored".to_string(),
            RuleOptions {
                files: vec!["src/*.ts".to_string()],
                allow: vec!["src/a.ts".to_string()],
                ..RuleOptions::default()
            },
        );
        for idx in 0..8 {
            options.insert(
                format!("local/extra-{idx:02}"),
                RuleOptions {
                    files: vec!["cmd/**/*.go".to_string(), "src/**/*.ts".to_string()],
                    allow_files: vec![format!("cmd/mod_{idx:03}.go")],
                    ..RuleOptions::default()
                },
            );
        }

        let mut owned_paths = vec![
            "src/a.ts".to_string(),
            "src/é.ts".to_string(),
            "src/日.ts".to_string(),
            "src/x[unclosedy.ts".to_string(),
            "src/nested/keep.ts".to_string(),
            "src/nested/skip.ts".to_string(),
        ];
        for idx in 0..300 {
            owned_paths.push(format!("cmd/mod_{idx:03}.go"));
        }
        let file_paths: Vec<&str> = owned_paths.iter().map(String::as_str).collect();

        let diagnostics = vec![
            Diagnostic::warning("local/zeta", "cmd/mod_010.go", TextRange::point(1, 1), "z1"),
            Diagnostic::warning("local/zeta", "cmd/mod_011.go", TextRange::point(1, 1), "z2"),
            Diagnostic::warning("local/alpha", "src/a.ts", TextRange::point(1, 1), "a1"),
            Diagnostic::error(
                "polint/capability",
                "<workspace>",
                TextRange::point(1, 1),
                "runtime block 1",
            )
            .with_evidence("rule", "local/runtime-blocked")
            .with_evidence("blockers", "polint.b, polint.a, , polint.a"),
            Diagnostic::error(
                "polint/capability",
                "<workspace>",
                TextRange::point(1, 1),
                "runtime block 2",
            )
            .with_evidence("rule", "local/runtime-blocked")
            .with_evidence("blockers", "polint.c, polint.b"),
            Diagnostic::error(
                "polint/capability",
                "<workspace>",
                TextRange::point(1, 1),
                "first unsupported reason",
            )
            .with_evidence("rule", "local/unsupported-with-diag"),
            Diagnostic::error(
                "polint/capability",
                "<workspace>",
                TextRange::point(1, 1),
                "second unsupported reason",
            )
            .with_evidence("rule", "local/unsupported-with-diag"),
        ];
        let observed = BTreeMap::from([
            ("local/zeta".to_string(), 42),
            ("local/alpha".to_string(), 7),
            ("local/extra-03".to_string(), 99),
        ]);

        assert_eq!(
            select_row_execution_mode(&plan.rules, &options, file_paths.len(), 4),
            RowExecutionMode::ParallelRules
        );
        assert_eq!(
            select_row_execution_mode(&plan.rules, &options, file_paths.len(), 1),
            RowExecutionMode::SerialRules {
                parallelize_files: false,
            }
        );

        let serial = plan.rule_execution_rows_with_jobs(
            &options,
            &file_paths,
            &diagnostics,
            &observed,
            &BTreeMap::new(),
            1,
        );
        let parallel = plan.rule_execution_rows_with_jobs(
            &options,
            &file_paths,
            &diagnostics,
            &observed,
            &BTreeMap::new(),
            4,
        );

        assert_eq!(parallel, serial);

        let order: Vec<&str> = parallel.iter().map(|row| row.rule_id.as_str()).collect();
        assert_eq!(
            &order[..10],
            &[
                "local/zeta",
                "local/alpha",
                "local/runtime-blocked",
                "local/unsupported-with-diag",
                "local/unsupported-no-diag",
                "local/unscoped",
                "local/dot-slash",
                "local/invalid-glob",
                "local/utf8-bytes",
                "local/allow-ignored",
            ]
        );

        let by_id = |id: &str| {
            parallel
                .iter()
                .find(|row| row.rule_id == id)
                .unwrap_or_else(|| panic!("missing row for {id}"))
        };

        let zeta = by_id("local/zeta");
        assert_eq!(zeta.files_in_scope, 290);
        assert_eq!(zeta.diagnostics_emitted, 2);
        assert_eq!(zeta.observed_events, 42);
        assert_eq!(zeta.outcome, crate::diagnostics::RULE_OUTCOME_ANALYZED);

        let dot_slash = by_id("local/dot-slash");
        assert_eq!(dot_slash.files_in_scope, 5);

        let invalid_glob = by_id("local/invalid-glob");
        assert_eq!(invalid_glob.files_in_scope, 1);

        let utf8_bytes = by_id("local/utf8-bytes");
        assert_eq!(utf8_bytes.files_in_scope, 1);

        let allow_ignored = by_id("local/allow-ignored");
        assert_eq!(allow_ignored.files_in_scope, 6);

        let unscoped = by_id("local/unscoped");
        assert_eq!(unscoped.files_in_scope, file_paths.len());

        let blocked = by_id("local/runtime-blocked");
        assert!(blocked.planned);
        assert!(blocked.capabilities_ok);
        assert_eq!(blocked.skipped_reason, None);
        assert_eq!(
            blocked.outcome,
            crate::diagnostics::RULE_OUTCOME_CAPABILITY_BLOCKED
        );
        assert_eq!(
            blocked.blocking_providers,
            vec![
                "polint.a".to_string(),
                "polint.b".to_string(),
                "polint.c".to_string(),
            ]
        );

        let unsupported_with_diag = by_id("local/unsupported-with-diag");
        assert!(!unsupported_with_diag.planned);
        assert!(!unsupported_with_diag.capabilities_ok);
        assert_eq!(
            unsupported_with_diag.skipped_reason.as_deref(),
            Some("first unsupported reason")
        );
        assert_eq!(
            unsupported_with_diag.outcome,
            crate::diagnostics::RULE_OUTCOME_CAPABILITY_BLOCKED
        );

        let unsupported_no_diag = by_id("local/unsupported-no-diag");
        assert!(!unsupported_no_diag.planned);
        assert!(!unsupported_no_diag.capabilities_ok);
        assert_eq!(unsupported_no_diag.skipped_reason, None);
        assert_eq!(
            unsupported_no_diag.outcome,
            crate::diagnostics::RULE_OUTCOME_NOT_PLANNED
        );
    }

    #[test]
    fn rule_execution_rows_single_large_scoped_rule_parallel_matches_serial() {
        let plan = AnalysisPlan::finish(
            vec![planned_rule("local/scoped"), planned_rule("local/unscoped")],
            Vec::new(),
            Vec::new(),
        );
        let options = BTreeMap::from([(
            "local/scoped".to_string(),
            RuleOptions {
                files: vec!["src/**/*.ts".to_string()],
                allow_files: vec!["**/skip_*.ts".to_string()],
                ..RuleOptions::default()
            },
        )]);

        let owned_paths: Vec<String> = (0..9_000)
            .map(|idx| {
                if idx % 10 == 0 {
                    format!("src/skip_{idx}.ts")
                } else if idx % 2 == 0 {
                    format!("src/mod_{idx}.ts")
                } else {
                    format!("cmd/mod_{idx}.go")
                }
            })
            .collect();
        let file_paths: Vec<&str> = owned_paths.iter().map(String::as_str).collect();

        assert_eq!(
            select_row_execution_mode(&plan.rules, &options, file_paths.len(), 4),
            RowExecutionMode::SerialRules {
                parallelize_files: true,
            }
        );

        let serial = plan.rule_execution_rows_with_jobs(
            &options,
            &file_paths,
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            1,
        );
        let parallel = plan.rule_execution_rows_with_jobs(
            &options,
            &file_paths,
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            4,
        );

        assert_eq!(parallel, serial);
        // Even indices (4,500) are under `src/*.ts`, minus multiples of 10 (900) skipped.
        assert_eq!(parallel[0].files_in_scope, 3_600);
        assert_eq!(parallel[1].files_in_scope, 9_000);
    }

    #[test]
    fn rule_execution_rows_tiny_repo_and_unscoped_rules_stay_serial() {
        let tiny_rules: Vec<PlannedRule> = (0..4)
            .map(|idx| planned_rule(&format!("local/tiny-{idx}")))
            .collect();
        let tiny_options: BTreeMap<String, RuleOptions> = tiny_rules
            .iter()
            .map(|rule| {
                (
                    rule.id.clone(),
                    RuleOptions {
                        files: vec!["src/**/*.ts".to_string()],
                        allow_files: vec!["**/generated/**".to_string()],
                        ..RuleOptions::default()
                    },
                )
            })
            .collect();
        assert_eq!(
            select_row_execution_mode(&tiny_rules, &tiny_options, 25, 8),
            RowExecutionMode::SerialRules {
                parallelize_files: false,
            }
        );
        assert_eq!(
            select_row_execution_mode(&tiny_rules, &tiny_options, 0, 8),
            RowExecutionMode::SerialRules {
                parallelize_files: false,
            }
        );

        let many_unscoped_rules: Vec<PlannedRule> = (0..40)
            .map(|idx| planned_rule(&format!("local/unscoped-{idx}")))
            .collect();
        assert_eq!(
            select_row_execution_mode(&many_unscoped_rules, &BTreeMap::new(), 10_000, 8),
            RowExecutionMode::SerialRules {
                parallelize_files: false,
            }
        );

        let empty = AnalysisPlan::empty();
        assert!(
            empty
                .rule_execution_rows(
                    &BTreeMap::new(),
                    &["src/a.ts"],
                    &[],
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                )
                .is_empty()
        );
    }

    #[test]
    fn fact_views_are_normalized_preserved_and_distinguished_in_plan_digest() {
        let make_rule = |id: &'static str, views: Vec<FactViewRequirement>| {
            Rule::from_parts_with_fact_views(
                move || RuleMeta {
                    id: id.to_string(),
                    description: "view test".to_string(),
                    severity: Severity::Warn,
                    kind: RuleKind::Check,
                },
                || Capabilities::new().syntax(),
                views,
                |_db, _ctx| Ok(()),
            )
        };

        let source_rule = make_rule(
            "local/check",
            vec![
                FactViewRequirement::generated(
                    "SourceFiles",
                    "polint::sdk::facts::SourceFiles<'_>",
                    "syntax",
                    "files",
                ),
                FactViewRequirement::generated(
                    "SourceFiles",
                    "polint::sdk::facts::SourceFiles<'_>",
                    "syntax",
                    "duplicate",
                ),
            ],
        );
        let packages_rule = make_rule(
            "local/check",
            vec![FactViewRequirement::generated(
                "Packages",
                "polint::sdk::facts::Packages<'_>",
                "syntax",
                "packages",
            )],
        );
        let go_types_syntax_rule = make_rule(
            "local/check",
            vec![FactViewRequirement::generated(
                "GoTypeDecls",
                "polint::sdk::facts::GoTypeDecls<'_>",
                "syntax",
                "decls",
            )],
        );
        let functions_rule = make_rule(
            "local/check",
            vec![FactViewRequirement::generated(
                "Functions",
                "polint::sdk::facts::Functions<'_>",
                "syntax",
                "functions",
            )],
        );
        let legacy_rule = rule(
            "local/check",
            "view test",
            Severity::Warn,
            Capabilities::new().syntax(),
        );

        let source_plan = AnalysisPlan::from_rules(&[source_rule], None, &BTreeMap::new());
        let packages_plan = AnalysisPlan::from_rules(&[packages_rule], None, &BTreeMap::new());
        let go_type_decls_plan =
            AnalysisPlan::from_rules(&[go_types_syntax_rule], None, &BTreeMap::new());
        let functions_plan = AnalysisPlan::from_rules(&[functions_rule], None, &BTreeMap::new());
        let legacy_plan = AnalysisPlan::from_rules(&[legacy_rule], None, &BTreeMap::new());

        assert_eq!(
            source_plan.rules()[0].fact_views,
            vec!["SourceFiles".to_string()]
        );
        assert_eq!(
            source_plan.active_demand(),
            BTreeSet::from([FactDemand::SourceFiles])
        );
        assert_eq!(
            packages_plan.active_demand(),
            BTreeSet::from([FactDemand::Packages])
        );
        assert_eq!(
            go_type_decls_plan.active_demand(),
            BTreeSet::from([FactDemand::GoTypeDecls])
        );
        assert_eq!(
            functions_plan.active_demand(),
            BTreeSet::from([FactDemand::Functions])
        );
        assert_eq!(
            legacy_plan.active_demand(),
            BTreeSet::from([FactDemand::CoarseSyntax])
        );

        let digests = BTreeSet::from([
            source_plan.digest().to_string(),
            packages_plan.digest().to_string(),
            go_type_decls_plan.digest().to_string(),
            functions_plan.digest().to_string(),
            legacy_plan.digest().to_string(),
        ]);
        assert_eq!(digests.len(), 5);

        let host_inputs = RulePlanInputs::collect_host_rules(
            &[crate::snapshot_protocol::HostRuleEntry::Rule {
                meta: RuleMeta {
                    id: "local/check".to_string(),
                    description: "view test".to_string(),
                    severity: Severity::Warn,
                    kind: RuleKind::Check,
                },
                capabilities: Capabilities::new().syntax(),
                fact_views: vec![
                    FactViewRequirement::generated(
                        "Packages",
                        "polint::sdk::facts::Packages<'_>",
                        "syntax",
                        "packages",
                    ),
                    FactViewRequirement::generated(
                        "SourceFiles",
                        "polint::sdk::facts::SourceFiles<'_>",
                        "syntax",
                        "files",
                    ),
                    FactViewRequirement::generated(
                        "Packages",
                        "polint::sdk::facts::Packages<'_>",
                        "syntax",
                        "packages_dup",
                    ),
                ],
            }],
            None,
        );
        let host_plan = AnalysisPlan::from_inputs(&host_inputs, &BTreeMap::new());
        assert_eq!(
            host_plan.rules()[0].fact_views,
            vec!["Packages".to_string(), "SourceFiles".to_string()]
        );
        assert_eq!(
            host_plan.active_demand(),
            BTreeSet::from([FactDemand::Packages, FactDemand::SourceFiles])
        );
    }

    #[test]
    fn active_demand_skips_unsupported_hard_rules_and_expands_unknown_views_conservatively() {
        let supported_source = Rule::from_parts_with_fact_views(
            || RuleMeta {
                id: "local/source".to_string(),
                description: "source".to_string(),
                severity: Severity::Warn,
                kind: RuleKind::Check,
            },
            || Capabilities::new().syntax(),
            vec![FactViewRequirement::generated(
                "SourceFiles",
                "polint::sdk::facts::SourceFiles<'_>",
                "syntax",
                "files",
            )],
            |_db, _ctx| Ok(()),
        );
        let blocked_deep = Rule::from_parts_with_fact_views(
            || RuleMeta {
                id: "local/blocked".to_string(),
                description: "blocked".to_string(),
                severity: Severity::Warn,
                kind: RuleKind::Check,
            },
            || Capabilities::new().cfg().calls(),
            vec![
                FactViewRequirement::generated("Cfg", "polint::sdk::facts::Cfg<'_>", "cfg", "cfg"),
                FactViewRequirement::generated(
                    "Calls",
                    "polint::sdk::facts::Calls<'_>",
                    "calls",
                    "calls",
                ),
            ],
            |_db, _ctx| Ok(()),
        );
        let plan =
            AnalysisPlan::from_rules(&[supported_source, blocked_deep], None, &BTreeMap::new());
        assert_eq!(
            plan.active_demand(),
            BTreeSet::from([FactDemand::SourceFiles])
        );

        let unknown_view_rule = Rule::from_parts_with_fact_views(
            || RuleMeta {
                id: "local/unknown-view".to_string(),
                description: "unknown view".to_string(),
                severity: Severity::Warn,
                kind: RuleKind::Check,
            },
            || Capabilities::new().syntax(),
            vec![FactViewRequirement::generated(
                "FutureSyntaxView",
                "polint::sdk::facts::FutureSyntaxView<'_>",
                "syntax",
                "future",
            )],
            |_db, _ctx| Ok(()),
        );
        let unknown_plan = AnalysisPlan::from_rules(&[unknown_view_rule], None, &BTreeMap::new());
        assert_eq!(
            unknown_plan.active_demand(),
            BTreeSet::from([FactDemand::CoarseSyntax])
        );
    }

    #[test]
    fn syntax_restore_mask_closes_required_joins_and_falls_back_conservatively() {
        // Foreign-key join closure: tests/branches/ts_components pull functions;
        // branches and coverage keep each other intact.
        assert_eq!(
            SyntaxRestoreMask::TESTS.with_required_joins(),
            SyntaxRestoreMask::TESTS.union(SyntaxRestoreMask::FUNCTIONS)
        );
        assert_eq!(
            SyntaxRestoreMask::TS_COMPONENTS.with_required_joins(),
            SyntaxRestoreMask::TS_COMPONENTS.union(SyntaxRestoreMask::FUNCTIONS)
        );
        assert_eq!(
            SyntaxRestoreMask::BRANCHES.with_required_joins(),
            SyntaxRestoreMask::BRANCHES
                .union(SyntaxRestoreMask::COVERAGE)
                .union(SyntaxRestoreMask::FUNCTIONS)
        );
        assert_eq!(
            SyntaxRestoreMask::COVERAGE.with_required_joins(),
            SyntaxRestoreMask::COVERAGE
                .union(SyntaxRestoreMask::BRANCHES)
                .union(SyntaxRestoreMask::FUNCTIONS)
        );

        // Leaf syntax families do not pull unrelated families.
        for leaf in [
            SyntaxRestoreMask::PACKAGES,
            SyntaxRestoreMask::FUNCTIONS,
            SyntaxRestoreMask::IMPORTS,
            SyntaxRestoreMask::TS_CLASSES,
            SyntaxRestoreMask::STRING_LITERALS,
            SyntaxRestoreMask::JSX_ATTRIBUTES,
            SyntaxRestoreMask::GO_TYPES,
        ] {
            assert_eq!(leaf.with_required_joins(), leaf);
        }

        let shallow_both =
            BTreeSet::from(["polint.source", "polint.go.syntax", "polint.ts.syntax"]);
        let shallow_metrics = BTreeSet::from([
            "polint.source",
            "polint.go.syntax",
            "polint.ts.syntax",
            "polint.metrics",
        ]);
        let deep_providers = BTreeSet::from([
            "polint.source",
            "polint.go.syntax",
            "polint.ts.syntax",
            "polint.module_graph",
        ]);

        // Every FactDemand variant maps deterministically to its narrow mask or ALL.
        for &demand in &FactDemand::ALL {
            let demands = BTreeSet::from([demand]);
            let mask = syntax_restore_mask_for_demand(&demands, &shallow_both);
            let expected = match demand {
                FactDemand::SourceFiles | FactDemand::ChangedFiles => SyntaxRestoreMask::EMPTY,
                FactDemand::Packages => SyntaxRestoreMask::PACKAGES,
                FactDemand::GoTypeDecls => SyntaxRestoreMask::GO_TYPES,
                FactDemand::GoTests => SyntaxRestoreMask::TESTS.union(SyntaxRestoreMask::FUNCTIONS),
                FactDemand::BranchObligations => SyntaxRestoreMask::BRANCHES
                    .union(SyntaxRestoreMask::COVERAGE)
                    .union(SyntaxRestoreMask::FUNCTIONS),
                FactDemand::TsComponents => {
                    SyntaxRestoreMask::TS_COMPONENTS.union(SyntaxRestoreMask::FUNCTIONS)
                }
                FactDemand::TsClasses => SyntaxRestoreMask::TS_CLASSES,
                FactDemand::JsxAttributes => SyntaxRestoreMask::JSX_ATTRIBUTES,
                FactDemand::Functions
                | FactDemand::FileMetrics
                | FactDemand::FunctionMetrics
                | FactDemand::ComplexityMetrics => SyntaxRestoreMask::FUNCTIONS,
                FactDemand::Imports => SyntaxRestoreMask::IMPORTS,
                FactDemand::StringLiterals => SyntaxRestoreMask::STRING_LITERALS,
                FactDemand::Events
                | FactDemand::CoarseSyntax
                | FactDemand::ResolvedImports
                | FactDemand::ModuleGraph
                | FactDemand::Symbols
                | FactDemand::References
                | FactDemand::Calls
                | FactDemand::ControlFlow
                | FactDemand::CallGraph
                | FactDemand::GoTypes
                | FactDemand::Routes
                | FactDemand::DataFlow
                | FactDemand::Evidence => SyntaxRestoreMask::ALL,
            };
            assert_eq!(mask, expected, "unexpected mask for {}", demand.label());
        }

        // Enabled polint.metrics always retains functions.
        assert_eq!(
            syntax_restore_mask_for_demand(
                &BTreeSet::from([FactDemand::Imports]),
                &shallow_metrics
            ),
            SyntaxRestoreMask::IMPORTS.union(SyntaxRestoreMask::FUNCTIONS)
        );
        // Any non-shallow provider forces full restore.
        assert_eq!(
            syntax_restore_mask_for_demand(&BTreeSet::from([FactDemand::Imports]), &deep_providers),
            SyntaxRestoreMask::ALL
        );
        assert_eq!(
            syntax_restore_mask_for_demand(
                &BTreeSet::from([FactDemand::Imports]),
                &BTreeSet::from(["polint.source", "polint.go.syntax", "polint.extensions"]),
            ),
            SyntaxRestoreMask::ALL
        );
        // Empty demand with syntax provider enabled falls back conservatively to ALL.
        assert_eq!(
            syntax_restore_mask_for_demand(&BTreeSet::new(), &shallow_both),
            SyntaxRestoreMask::ALL
        );
        assert_eq!(
            syntax_restore_mask_for_demand(&BTreeSet::new(), &BTreeSet::from(["polint.source"])),
            SyntaxRestoreMask::EMPTY
        );

        // Plan-level conservative fallbacks: unknown capability, unknown view, legacy syntax.
        let legacy_plan = AnalysisPlan::from_capability_names(&["syntax"]);
        assert_eq!(
            legacy_plan.syntax_restore_mask(&legacy_plan.active_demand(), &shallow_both),
            SyntaxRestoreMask::ALL
        );
        let events_plan = AnalysisPlan::from_capability_names(&["events"]);
        assert_eq!(
            events_plan.syntax_restore_mask(&events_plan.active_demand(), &shallow_both),
            SyntaxRestoreMask::ALL
        );
        let unknown_view_rule = Rule::from_parts_with_fact_views(
            || RuleMeta {
                id: "local/unknown-view".to_string(),
                description: "unknown view".to_string(),
                severity: Severity::Warn,
                kind: RuleKind::Check,
            },
            || Capabilities::new().syntax(),
            vec![FactViewRequirement::generated(
                "FutureSyntaxView",
                "polint::sdk::facts::FutureSyntaxView<'_>",
                "syntax",
                "future",
            )],
            |_db, _ctx| Ok(()),
        );
        let unknown_view_plan =
            AnalysisPlan::from_rules(&[unknown_view_rule], None, &BTreeMap::new());
        assert_eq!(
            unknown_view_plan
                .syntax_restore_mask(&unknown_view_plan.active_demand(), &shallow_both),
            SyntaxRestoreMask::ALL
        );

        let mut unknown_opt_plan = AnalysisPlan::from_capability_names(&["imports"]);
        unknown_opt_plan.rules[0]
            .requested_capabilities
            .push("future_cap".to_string());
        unknown_opt_plan.rules[0]
            .optional_capabilities
            .push("future_cap".to_string());
        assert_eq!(
            unknown_opt_plan
                .syntax_restore_mask(&BTreeSet::from([FactDemand::Imports]), &shallow_both),
            SyntaxRestoreMask::ALL
        );
    }

    #[test]
    fn compiled_scope_summary_filtering_matches_free_api_and_options_digests_stay_distinct() {
        let make_rule = || {
            Rule::from_parts(
                || RuleMeta {
                    id: "local/scoped".to_string(),
                    description: "scoped rule".to_string(),
                    severity: Severity::Warn,
                    kind: RuleKind::Check,
                },
                || Capabilities::new().syntax(),
                |_db, _ctx| Ok(()),
            )
        };

        let base_opts = RuleOptions {
            files: vec!["./src/**/*.ts".to_string(), "*[unclosed*".to_string()],
            allow_files: vec!["**/generated/**".to_string()],
            allow: vec!["src/exact.ts".to_string()],
            settings: BTreeMap::from([("mode".to_string(), toml::Value::String("strict".into()))]),
            ..RuleOptions::default()
        };
        let mut diff_files = base_opts.clone();
        diff_files.files = vec!["src/**/*.go".to_string()];
        let mut diff_allow_files = base_opts.clone();
        diff_allow_files.allow_files = vec!["**/vendor/**".to_string()];
        let mut diff_allow = base_opts.clone();
        diff_allow.allow = vec!["src/other.ts".to_string()];
        let mut diff_settings = base_opts.clone();
        diff_settings
            .settings
            .insert("mode".to_string(), toml::Value::String("relaxed".into()));

        let plan_for = |opts: RuleOptions| {
            AnalysisPlan::from_rules(
                &[make_rule()],
                None,
                &BTreeMap::from([("local/scoped".to_string(), opts)]),
            )
        };
        let base_plan = plan_for(base_opts.clone());
        let digests = [
            base_plan.digest().to_string(),
            plan_for(diff_files).digest().to_string(),
            plan_for(diff_allow_files).digest().to_string(),
            plan_for(diff_allow).digest().to_string(),
            plan_for(diff_settings).digest().to_string(),
        ];
        let unique: BTreeSet<&str> = digests.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), digests.len());

        let paths: Vec<String> = (0..1_200)
            .map(|i| match i % 5 {
                0 => format!("src/mod_{i}.ts"),
                1 => format!("src/generated/mod_{i}.ts"),
                2 => format!("other/x[unclosed_{i}"),
                3 => "src/exact.ts".to_string(),
                _ => format!("vendor/mod_{i}.go"),
            })
            .collect();
        let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let expected = path_refs
            .iter()
            .filter(|path| crate::sdk::scope::file_matches_globs(&base_opts, path))
            .count();
        assert_eq!(
            count_files_in_scope(&base_opts, &path_refs, false),
            expected
        );
        assert_eq!(count_files_in_scope(&base_opts, &path_refs, true), expected);

        let mut db = crate::core::AnalysisDb::new();
        for path in &paths[..16] {
            db.add_file(
                std::path::PathBuf::from(path),
                path.clone(),
                "export const x = 1;\n".to_string(),
            );
        }
        let file_refs: Vec<&SourceFile> = db.files().iter().collect();
        assert!(rule_matches_any_file(&base_plan.rules[0], &file_refs));
        let empty_scope_rule = PlannedRule {
            files: Vec::new(),
            allow_files: Vec::new(),
            ..base_plan.rules[0].clone()
        };
        assert!(rule_matches_any_file(&empty_scope_rule, &file_refs));
        assert!(!rule_matches_any_file(&empty_scope_rule, &[]));
    }

    #[test]
    fn is_exclusively_changed_files_enforces_strict_narrow_demand_boundary() {
        use crate::core::RuleKind;

        let make_rule =
            |id: &str,
             capabilities: Capabilities,
             views: &[(&'static str, &'static str, &'static str)]| {
                let meta = RuleMeta {
                    id: id.to_string(),
                    description: id.to_string(),
                    severity: Severity::Warn,
                    kind: RuleKind::Review,
                };
                Rule::from_parts_with_fact_views(
                    move || meta.clone(),
                    move || capabilities,
                    views
                        .iter()
                        .map(|(view_type, type_path, capability)| {
                            FactViewRequirement::generated(view_type, type_path, capability, "view")
                        })
                        .collect(),
                    |_db, _ctx| Ok(()),
                )
            };
        let plan_of = |rules: &[Rule]| AnalysisPlan::from_rules(rules, None, &BTreeMap::new());

        let changed_only = make_rule(
            "review/changed-only",
            Capabilities::new().changeset(),
            &[(
                "ChangedFiles",
                "polint::sdk::facts::ChangedFiles<'_>",
                "changeset",
            )],
        );
        let zero_view = make_rule("review/zero-view", Capabilities::new(), &[]);
        let source_and_changed = make_rule(
            "review/source-and-changed",
            Capabilities::new().changeset().syntax(),
            &[
                (
                    "ChangedFiles",
                    "polint::sdk::facts::ChangedFiles<'_>",
                    "changeset",
                ),
                (
                    "SourceFiles",
                    "polint::sdk::facts::SourceFiles<'_>",
                    "syntax",
                ),
            ],
        );
        let functions_and_changed = make_rule(
            "review/functions-and-changed",
            Capabilities::new().changeset().syntax(),
            &[
                (
                    "ChangedFiles",
                    "polint::sdk::facts::ChangedFiles<'_>",
                    "changeset",
                ),
                ("Functions", "polint::sdk::facts::Functions<'_>", "syntax"),
            ],
        );
        let legacy_changeset = make_rule(
            "review/legacy-changeset",
            Capabilities::new().changeset(),
            &[],
        );
        let optional_call_graph = make_rule(
            "review/optional-call-graph",
            Capabilities::new().changeset().call_graph_optional(),
            &[
                (
                    "ChangedFiles",
                    "polint::sdk::facts::ChangedFiles<'_>",
                    "changeset",
                ),
                (
                    "CallGraph",
                    "polint::sdk::facts::CallGraph<'_>",
                    "call_graph",
                ),
            ],
        );
        let unknown_view = make_rule(
            "review/unknown-view",
            Capabilities::new().changeset(),
            &[
                (
                    "ChangedFiles",
                    "polint::sdk::facts::ChangedFiles<'_>",
                    "changeset",
                ),
                (
                    "FutureView",
                    "polint::sdk::facts::FutureView<'_>",
                    "changeset",
                ),
            ],
        );
        let unsupported_cfg = make_rule(
            "review/unsupported-cfg",
            Capabilities::new().cfg(),
            &[("Cfg", "polint::sdk::facts::Cfg<'_>", "cfg")],
        );

        assert!(plan_of(std::slice::from_ref(&changed_only)).is_exclusively_changed_files());
        assert!(plan_of(&[changed_only.clone(), zero_view.clone()]).is_exclusively_changed_files());
        assert!(!plan_of(&[]).is_exclusively_changed_files());
        assert!(!plan_of(&[zero_view]).is_exclusively_changed_files());
        assert!(
            !plan_of(&[changed_only.clone(), source_and_changed]).is_exclusively_changed_files()
        );
        assert!(
            !plan_of(&[changed_only.clone(), functions_and_changed]).is_exclusively_changed_files()
        );
        assert!(!plan_of(&[legacy_changeset]).is_exclusively_changed_files());
        assert!(!plan_of(&[optional_call_graph]).is_exclusively_changed_files());
        assert!(!plan_of(&[unknown_view]).is_exclusively_changed_files());
        assert!(!plan_of(&[changed_only, unsupported_cfg]).is_exclusively_changed_files());
    }
}
