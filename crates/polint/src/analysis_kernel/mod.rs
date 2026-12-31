use crate::analysis_plan::{AnalysisPlan, FactDemand};
use crate::cache::Cache;
use crate::config::LoadedConfig;
use crate::core::{AnalysisDb, CapabilitySupportView};
use crate::diagnostics::{Diagnostic, TextRange};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[rustfmt::skip]
#[cfg(test)] mod debug;
pub(crate) mod call_cache;
mod completeness;
pub(crate) use completeness::pipeline_failure_unknowns;
#[cfg(test)]
mod dispatch_tests;
pub(crate) mod go_syntax_projection;
pub(crate) mod host;
pub(crate) mod incremental;
mod metadata;
pub(crate) mod metrics_projection;
#[cfg(all(test, feature = "lang-typescript"))]
mod name_match_tests;
mod outcome;
#[cfg(feature = "lang-typescript")]
pub(crate) mod package_graphs;
mod provider;
pub(crate) mod resource;
mod store;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(all(test, feature = "lang-typescript"))]
mod ts_types_tests;
pub(crate) mod validation;

pub(crate) use metadata::{
    FactConfidence, FactFamily, FactMeta, FactMetaStore, FactPrecision, FactRef, MissingFactMeta,
    ValidationStatus, resolution_metadata, resolution_status_metadata, stable_key_text_from_parts,
    symbol_metadata, write_stable_key_text,
};
#[cfg(all(test, feature = "eval"))]
pub(crate) use outcome::hard_dependencies;
pub(crate) use outcome::provider_outcome_rows;
pub(crate) use outcome::{
    ProviderFailureReason, ProviderFailureStage, ProviderOutcome, ProviderOutcomeStatus,
    ProviderOutcomeTracker, ProviderOutputIdentity, ValidationDowngrades,
};
#[cfg(test)]
pub(crate) use provider::ProviderKind;
#[cfg(test)]
pub(crate) use provider::{CachePolicy, SchemaVersion};
pub(crate) use provider::{
    PrecisionCeiling, ProviderCtx, ProviderManifest, ProviderRunResult,
    providers_enabled_by_demand, providers_enabled_for_empty_plan, run_named_provider,
    scheduled_order, scheduled_order_for_enabled,
};
pub(crate) use store::StoreStatus;

#[cfg(test)]
thread_local! {
    static SOURCE_SUMMARY_PROJECTION_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INPUT_SNAPSHOT_BUILD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LIFECYCLE_PROBE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FULL_DISCOVERY_LOAD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CHANGED_ONLY_LOAD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CHANGED_ONLY_SOURCE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn record_input_snapshot_build_for_test() {
    INPUT_SNAPSHOT_BUILD_CALLS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
pub(crate) fn record_lifecycle_probe_for_test() {
    LIFECYCLE_PROBE_CALLS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn source_summary_projection_calls_for_test() -> usize {
    SOURCE_SUMMARY_PROJECTION_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn input_snapshot_build_calls_for_test() -> usize {
    INPUT_SNAPSHOT_BUILD_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn lifecycle_probe_calls_for_test() -> usize {
    LIFECYCLE_PROBE_CALLS.with(std::cell::Cell::get)
}

/// Rule id for scope-versus-analysis notes.
pub(crate) const SCOPE_RULE_ID: &str = "polint/scope";

/// Capabilities whose analysis crosses file boundaries, so requesting one loads
/// every discovered file regardless of any rule's `files` list.
const CROSS_FILE_CAPABILITIES: [&str; 11] = [
    "calls",
    "call_graph",
    "control_flow",
    "dataflow",
    "evidence",
    "go_types",
    "module_graph",
    "references",
    "resolved_imports",
    "routes",
    "symbols",
];

/// Notes rules whose `files` list is strictly narrower than the analysed set.
///
/// A cross-file capability makes the kernel load every discovered file, so
/// `files` narrows *reporting*, not analysis. That is invisible in the output
/// and is regularly mistaken for a way to bound a slow scan, so say it once per
/// affected rule instead of leaving it to folklore.
fn rule_scope_narrower_than_analysis(plan: &AnalysisPlan, db: &AnalysisDb) -> Vec<Diagnostic> {
    let analyzed = db.files().len();
    if analyzed == 0 {
        return Vec::new();
    }
    let paths = db
        .files()
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect::<Vec<_>>();
    plan.rules()
        .iter()
        .filter_map(|rule| {
            if rule.files.is_empty() {
                return None;
            }
            let cross_file = rule
                .requested_capabilities
                .iter()
                .filter(|capability| CROSS_FILE_CAPABILITIES.contains(&capability.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            if cross_file.is_empty() {
                return None;
            }
            let globs = crate::config::build_glob_set(&rule.files).ok()?;
            let in_scope = paths.iter().filter(|path| globs.is_match(path)).count();
            if in_scope >= analyzed {
                return None;
            }
            Some(
                Diagnostic::info(
                    SCOPE_RULE_ID.to_string(),
                    "<workspace>",
                    crate::diagnostics::TextRange::point(1, 1),
                    format!(
                        "Rule `{}` reports on {in_scope} of {analyzed} analyzed files, but `{}` \
                         analyzes every discovered file.",
                        rule.id,
                        cross_file.join("`, `")
                    ),
                )
                .with_evidence("rule", rule.id.clone())
                .with_evidence("files_in_scope", in_scope.to_string())
                .with_evidence("analyzed_files", analyzed.to_string())
                .with_evidence("cross_file_capabilities", cross_file.join(","))
                .with_help(
                    "`files` narrows which findings are reported, not which files are analyzed. \
                     Bound the analysis with `[languages.go] package_patterns` and \
                     `include_tests`, or with `[workspace] include` / `exclude`.",
                ),
            )
        })
        .collect()
}

#[cfg(feature = "lang-typescript")]
fn ts_selection_issue_diagnostics(
    issues: &[crate::ts::module_graph::selection::SelectionIssue],
    excluded_files: &[String],
) -> Vec<Diagnostic> {
    use crate::ts::module_graph::selection::SelectionOpenReason;
    let mut rows = issues
        .iter()
        .filter_map(|issue| {
            let (reason_code, detail) = match &issue.reason {
                SelectionOpenReason::Builtin(name) => {
                    ("builtin", format!("Node built-in `{name}`"))
                }
                SelectionOpenReason::DynamicExpression => (
                    "dynamic_expression",
                    "non-literal dynamic import expression".to_string(),
                ),
                SelectionOpenReason::Unresolved => (
                    "unresolved",
                    format!("unresolved module specifier `{}`", issue.specifier),
                ),
                SelectionOpenReason::UnsupportedFile(ext) => (
                    "unsupported_file",
                    format!("unsupported file `{ext}` for `{}`", issue.specifier),
                ),
                SelectionOpenReason::OutsideRoot => (
                    "outside_root",
                    format!("target for `{}` escapes repository root", issue.specifier),
                ),
                SelectionOpenReason::WorkspaceExcluded(_)
                | SelectionOpenReason::PackageNotNamed(_) => return None,
                SelectionOpenReason::LooseNodeModulesFile(path) => (
                    "loose_node_modules_file",
                    format!(
                        "loose file `{path}` directly under `node_modules` belongs to no package and has no package graph"
                    ),
                ),
                SelectionOpenReason::Refused(detail) => {
                    ("refused", format!("refused input ({detail})"))
                }
                SelectionOpenReason::ResolverError(detail) => (
                    "resolver_error",
                    format!("resolver error for `{}` ({detail})", issue.specifier),
                ),
                SelectionOpenReason::PartialParse => (
                    "partial_parse",
                    "file parsed with syntax errors; module requests may be incomplete".to_string(),
                ),
                SelectionOpenReason::TooLarge => (
                    "too_large",
                    "file exceeds maximum source read limit and was not traversed".to_string(),
                ),
            };
            let syntax = match issue.syntax {
                crate::analysis_api::ImportSyntax::Import => "import",
                crate::analysis_api::ImportSyntax::Require => "require",
                crate::analysis_api::ImportSyntax::DynamicImport => "dynamic_import",
            };
            Some((
                issue.importer.clone(),
                issue.specifier.clone(),
                syntax,
                reason_code,
                detail,
            ))
        })
        .collect::<Vec<_>>();
    rows.sort();
    rows.dedup();
    let mut diagnostics: Vec<Diagnostic> = excluded_files
        .iter()
        .map(|relative_path| {
            Diagnostic::info(
                SCOPE_RULE_ID.to_string(),
                relative_path.clone(),
                crate::diagnostics::TextRange::point(1, 1),
                format!(
                    "Entry-selected TS/JS file `{relative_path}` was omitted by `[workspace] exclude`."
                ),
            )
            .with_evidence("selection_filter", "workspace_exclude")
        })
        .collect();
    diagnostics.extend(rows.into_iter().map(
        |(importer, specifier, syntax, reason_code, detail)| {
            let mut diag = Diagnostic::info(
                SCOPE_RULE_ID.to_string(),
                importer.clone(),
                crate::diagnostics::TextRange::point(1, 1),
                format!("TS/JS entry selection left `{importer}` open ({detail})."),
            )
            .with_evidence("selection_issue", reason_code)
            .with_evidence("syntax", syntax);
            if !specifier.is_empty() {
                diag = diag.with_evidence("specifier", specifier);
            }
            diag
        },
    ));
    diagnostics
}

/// A named package that was not analysed is said: what is given to it is lost there.
#[cfg(feature = "lang-typescript")]
fn unread_package_diagnostics(
    selected: &crate::ts::module_graph::selection::SelectionOutput,
    left_out: &BTreeMap<String, String>,
) -> Vec<Diagnostic> {
    use crate::ts::module_graph::selection::package_of_install;
    let unread = selected.unread_packages.iter().map(|(name, importer)| {
        let why = match importer {
            Some(importer) => format!(
                "`{importer}` imports it, but it is not installed, or an exclude pattern \
                 leaves it out"
            ),
            None => "no analyzed file imports it".to_string(),
        };
        (name.as_str(), why)
    });
    let left_out = left_out.iter();
    let left_out = left_out.map(|(install, why)| (package_of_install(install), why.clone()));
    unread
        .chain(left_out)
        .map(|(name, why)| {
            Diagnostic::info(
                SCOPE_RULE_ID.to_string(),
                "<workspace>",
                crate::diagnostics::TextRange::point(1, 1),
                format!("`{name}` was not analyzed for `[languages.ts] package_graphs`: {why}."),
            )
            .with_evidence("package", name.to_string())
        })
        .collect()
}

fn log_loaded_source_files(db: &AnalysisDb) {
    if !tracing::enabled!(target: "polint::kernel", tracing::Level::INFO) {
        return;
    }
    let files = db.files();
    let total_bytes: usize = files.iter().map(|f| f.source.len()).sum();
    let (mut go, mut ts, mut go_bytes, mut ts_bytes) = (0usize, 0usize, 0usize, 0usize);
    for f in files.iter() {
        match f.language {
            crate::core::Language::Go => {
                go += 1;
                go_bytes += f.source.len();
            }
            crate::core::Language::TypeScript
            | crate::core::Language::Tsx
            | crate::core::Language::JavaScript
            | crate::core::Language::Jsx => {
                ts += 1;
                ts_bytes += f.source.len();
            }
            _ => {}
        }
    }
    tracing::info!(
        target: "polint::kernel",
        files = files.len(),
        total_mb = total_bytes / 1_048_576,
        go,
        go_mb = go_bytes / 1_048_576,
        ts,
        ts_mb = ts_bytes / 1_048_576,
        "phase: source files loaded"
    );
}

fn skipped_direct_summaries_result(
    db: &AnalysisDb,
    input_snapshot: &incremental::InputSnapshot,
    upstream_digests: &std::collections::BTreeMap<&'static str, incremental::Digest>,
) -> ProviderRunResult {
    // Historical run() still recorded an empty post-SCC digest when the deep
    // refinement stack was gated off.
    let absent = |id: &'static str| {
        upstream_digests.get(id).cloned().unwrap_or_else(|| {
            incremental::Digest::absent(incremental::DigestKind::ProviderOutput, id)
        })
    };
    let go_ts = [absent("polint.go.syntax"), absent("polint.ts.syntax")];
    let final_output = crate::analysis::summaries::store::SummaryOutput {
        summaries: db.summary_facts().to_vec(),
        events: db.summary_events().to_vec(),
    };
    let interner = db.stable_key_interner();
    let output_digest = crate::analysis::summaries::provider::direct_summaries_output_digest(
        AnalysisKernel::provider_manifest("polint.direct_summaries"),
        input_snapshot,
        &absent("polint.semantic_mir"),
        &absent("polint.cfg"),
        &absent("polint.calls"),
        &absent("polint.abstract_domains"),
        &absent("polint.symbol_graph"),
        &absent("polint.module_topology"),
        &go_ts,
        &interner,
        &crate::analysis::summaries::provider::callable_stable_key_map(db),
        &final_output,
    );
    ProviderRunResult {
        counts: Default::default(),
        diagnostics: Vec::new(),
        cache_stats: incremental::CacheStats::default(),
        output_digest: Some(output_digest),
        execution: Default::default(),
    }
}

struct ScheduledProviderResults {
    capability_support: CapabilitySupportView,
    input_snapshot: Option<Arc<incremental::InputSnapshot>>,
    scc_closure: Option<crate::analysis::summaries::provider::SccClosureProviderOutput>,
    provider_tracker: ProviderOutcomeTracker,
    provider_telemetry: Vec<incremental::ProviderTelemetry>,
    provider_outputs: Vec<incremental::ProviderOutputMeta>,
    ts_package_capture: Option<crate::ts::semantic_graph_build::TsValueFlowProjectionCapture>,
}

/// `syntax_level_rule_check` marks a rule check whose enabled providers stay
/// within source, syntax, and metrics. `disposable_shallow_check` additionally
/// guarantees that neither validation nor the semantic store reads input
/// snapshots, synthetic skipped-summary digests, or fallback source projections.
#[expect(
    clippy::too_many_arguments,
    reason = "provider scheduling passes run inputs, demand gates, and mutable diagnostic sink separately"
)]
fn run_scheduled_providers<'a>(
    db: &'a mut AnalysisDb,
    input: &KernelInput<'a>,
    input_snapshot: Option<Arc<incremental::InputSnapshot>>,
    enabled_providers: &std::collections::BTreeSet<&'static str>,
    syntax_level_rule_check: bool,
    disposable_shallow_check: bool,
    capture_ts_package_flows: bool,
    isolated_package_build: bool,
    prepared_ts_package_projection: Option<
        crate::ts::semantic_graph_build::PreparedTsPackageGraphProjection,
    >,
    ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
    diagnostics: &mut Vec<Diagnostic>,
    analysis_cache: crate::cache::analysis_cache_adapter::SharedAnalysisCache,
) -> anyhow::Result<ScheduledProviderResults> {
    let mut provider_outputs = Vec::new();
    let mut upstream_digests = std::collections::BTreeMap::new();
    let capability_support = input.plan.support_view().clone();
    let conservative_resolver =
        ts_resolver_config == crate::ts::module_graph::TsResolverConfig::Conservative;
    let host_scope = crate::analysis_kernel::host::ProviderHostSessionScope::install_lazy(
        crate::analysis_kernel::host::KernelHostSession {
            cache: input.cache.clone(),
            loaded: input.loaded.clone(),
            input_snapshot,
            plan: input.plan.clone(),
            capability_support,
            scc_closure: None,
            go_semantic_prefetch: None,
            capture_ts_package_flows,
            isolated_package_build,
            ts_package_capture: None,
            prepared_ts_package_projection,
            ts_resolver_config,
        },
    );
    let mut host_services = crate::analysis_kernel::host::FacadeHostServices {
        plan_digest: input.plan.digest().to_string(),
        analysis_cache: Some(analysis_cache),
    };
    let mut host_attachment = crate::analysis_kernel::host::FacadeHostAttachment::default();
    let mut tracker = ProviderOutcomeTracker::from_manifests(
        AnalysisKernel::provider_manifests(),
        enabled_providers,
    )
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let mut provider_telemetry = Vec::with_capacity(AnalysisKernel::provider_manifests().len());
    let mut envelope = resource::ResourceEnvelope::from_env();
    let mut call_cache = CallCacheState::Inactive;
    // Emit a provider_outputs row for every manifest entry (historical identity),
    // but only execute providers selected by capability closure.
    for provider_id in scheduled_order() {
        if provider_id == call_cache::CACHED_PROVIDERS[0] {
            call_cache = call_cache.restore_or_compute(db);
        }
        let selected = enabled_providers.contains(provider_id);
        let blockers = if selected {
            tracker
                .can_run(provider_id)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?
        } else {
            Vec::new()
        };
        let ready = selected && blockers.is_empty() && !envelope.exhausted();
        if selected && !ready && envelope.exhausted() {
            // The envelope is a *safety net*: the run stops adding facts rather
            // than being killed by the OOM reaper with nothing to report. The
            // capabilities this provider backs degrade through the normal
            // outcome path, and the run emits one `polint/resource-budget`
            // diagnostic (below) that `polint unknowns` surfaces.
            tracker
                .record_failure(
                    provider_id,
                    ProviderOutcomeStatus::BudgetExceeded,
                    ProviderFailureStage::Execution,
                    ProviderFailureReason::MemoryCeiling,
                )
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        } else if selected && !ready {
            tracker
                .record_dependency_blocked(provider_id, blockers)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        }
        let stage_started = std::time::Instant::now();
        let deferred_before = db.deferred_syntax_metadata_len();
        let stage_rss_before = crate::measure::current_rss_bytes();
        let restored = match &call_cache {
            CallCacheState::Restored(providers)
                if ready && call_cache::restores(provider_id, input.plan) =>
            {
                providers.get(provider_id).cloned()
            }
            _ => None,
        };
        let result = if let Some(restored) = restored {
            // Restored from the call-resolution cache: the provider's facts are
            // in the database already and it reports the digest and diagnostics
            // the computing run recorded. It did not run, so it reports no
            // counters.
            let mut cache_stats = incremental::CacheStats::default();
            cache_stats.record_hit();
            ProviderRunResult {
                diagnostics: restored.diagnostics,
                cache_stats,
                output_digest: Some(restored.output_digest),
                execution: Default::default(),
                counts: std::collections::BTreeMap::new(),
            }
        } else if ready {
            let mut ctx = ProviderCtx {
                facts: &mut *db,
                host: &mut host_services,
                config_digest: input.config_digest,
                rule_digest: input.rule_digest,
                parallel: input.parallel,
                upstream_digests: &upstream_digests,
                host_attachment: &mut host_attachment,
            };
            run_named_provider(provider_id, &mut ctx)
        } else if provider_id == "polint.direct_summaries" && !disposable_shallow_check {
            let snapshot =
                crate::analysis_kernel::host::with_provider_host_session_mut(|session| {
                    session.get_or_build_input_snapshot(db, input.config_digest, input.rule_digest)
                });
            skipped_direct_summaries_result(db, &snapshot, &upstream_digests)
        } else {
            ProviderRunResult {
                diagnostics: Vec::new(),
                cache_stats: incremental::CacheStats::default(),
                output_digest: None,
                execution: Default::default(),
                counts: std::collections::BTreeMap::new(),
            }
        };
        call_cache.observe(db, provider_id, ready, &result);
        let stage_elapsed_ms = ready.then(|| stage_started.elapsed().as_millis() as u64);
        // A provider owns the truth of whether its output is usable. Never let
        // a failed result's digest enter the dependency map or the identity
        // report; downstream blockers must observe the failure immediately.
        let execution = result.execution;
        let execution_succeeded =
            matches!(execution, crate::analysis_api::ProviderExecution::Succeeded);
        let output_digest = if execution_succeeded {
            result.output_digest
        } else {
            None
        };
        // A syntax provider without a native identity falls back to a digest
        // over the metadata of the facts it produced, so any of those it
        // deferred must be recorded before the fallback reads them on a
        // non-disposable run. A provider that restored nothing — no sources in
        // its language — deferred nothing, and the other provider's deferred
        // rows are not its to read.
        let deferred_by_provider = db.deferred_syntax_metadata_len() > deferred_before;
        if !disposable_shallow_check
            && output_digest.is_none()
            && crate::analysis_plan::is_syntax_provider(provider_id)
            && deferred_by_provider
        {
            db.record_deferred_syntax_metadata();
        }
        if ready {
            envelope.observe(provider_id);
            let stage_rss_after = crate::measure::current_rss_bytes();
            let interner = db.stable_key_interner();
            tracing::info!(
                target: "polint::kernel::stage",
                provider = provider_id,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                rss_mb = stage_rss_after / (1024 * 1024),
                rss_delta_mb = stage_rss_after.saturating_sub(stage_rss_before) / (1024 * 1024),
                peak_rss_mb = crate::measure::peak_rss_bytes() / (1024 * 1024),
                facts = db.fact_meta().row_count() + db.deferred_syntax_metadata_len(),
                keys = interner.len(),
                key_mb = interner.text_bytes() / (1024 * 1024),
                digest = output_digest.as_ref().map_or("-", |digest| digest.value.as_str()),
                "stage done"
            );
        }
        if provider_id == "polint.go.syntax" {
            tracing::info!(target: "polint::kernel", "phase: go.syntax done");
        } else if provider_id == "polint.ts.syntax" {
            tracing::info!(target: "polint::kernel", "phase: ts.syntax done");
        }
        diagnostics.extend(result.diagnostics);
        let cache_stats = result.cache_stats;
        provider_telemetry.push(
            incremental::ProviderTelemetry::new(provider_id, cache_stats.clone())
                .with_stage(stage_elapsed_ms, result.counts),
        );
        let manifest = AnalysisKernel::provider_manifest(provider_id);
        let succeeded = ready && execution_succeeded;
        if succeeded {
            // Compute any fallback summary projection at most once and reuse
            // it for both provider_outputs and tracker/upstream identity.
            let (native_digest, skipped_in_memory_digest) = match output_digest.clone() {
                Some(digest) => (digest, false),
                None if disposable_shallow_check => (
                    incremental::Digest::skipped_in_memory_output(provider_id),
                    true,
                ),
                None => (
                    incremental::provider_output_digest_from_manifest(
                        manifest,
                        &provider_output_summary_parts(db, manifest),
                    ),
                    false,
                ),
            };
            provider_outputs.push(AnalysisKernel::provider_output_for_with_optional_digest(
                provider_id,
                db,
                cache_stats,
                Some(native_digest.clone()),
                true,
            ));
            let recorded_digest = match provider_id {
                // The canonical projection makes the go.syntax identity
                // independent of the adapter's encoding, for the providers
                // that key their caches on it. A syntax-level rule check
                // runs none of them — the metrics provider keys its layer on
                // its own canonical inputs — and past them the identity
                // reaches only the run report, which a rule check neither
                // prints nor persists, so it keeps the adapter's native
                // digest.
                "polint.go.syntax" if !syntax_level_rule_check => {
                    let parser_diagnostics = diagnostics
                        .iter()
                        .filter(|diagnostic| diagnostic.rule_id == "parser/go")
                        .cloned()
                        .collect::<Vec<_>>();
                    crate::analysis_kernel::go_syntax_projection::canonical_go_syntax_digest(
                        db,
                        input.cache,
                        output_digest.as_ref(),
                        &parser_diagnostics,
                    )
                    .unwrap_or(native_digest)
                }
                _ => native_digest,
            };
            let identity = incremental::provider_output_identity_from_manifest(
                manifest,
                recorded_digest.clone(),
            );
            tracker
                .record_success(provider_id, identity)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            if !skipped_in_memory_digest {
                upstream_digests.insert(provider_id, recorded_digest);
            }
        } else {
            if let Some(digest) = output_digest.clone() {
                upstream_digests.insert(provider_id, digest);
            }
            provider_outputs.push(AnalysisKernel::provider_output_for_with_optional_digest(
                provider_id,
                db,
                cache_stats,
                output_digest,
                false,
            ));
            if ready
                && let crate::analysis_api::ProviderExecution::Failed { stage, reason } = execution
            {
                let (status, stage, reason) = provider_failure_outcome(stage, reason);
                tracker
                    .record_failure(provider_id, status, stage, reason)
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            }
        }
        if provider_id == "polint.go.syntax" && succeeded {
            let needs_go_semantic =
                !isolated_package_build && enabled_providers.contains("polint.go.semantic");
            let can_use_call_cache = !capture_ts_package_flows
                && !isolated_package_build
                && conservative_resolver
                && call_cache::cache_dir(input.cache).is_some()
                && call_cache::eligible(input.plan, db, enabled_providers);
            if can_use_call_cache {
                let snapshot =
                    crate::analysis_kernel::host::with_provider_host_session_mut(|session| {
                        session.get_or_build_input_snapshot(
                            db,
                            input.config_digest,
                            input.rule_digest,
                        )
                    });
                call_cache = CallCacheState::decide(
                    db,
                    input,
                    &snapshot,
                    enabled_providers,
                    &upstream_digests,
                );
            }
            if needs_go_semantic
                && (!call_cache.will_restore()
                    || !call_cache::restores("polint.go.semantic", input.plan))
            {
                start_go_semantic_prefetch(db, input, &upstream_digests);
            }
        }
    }

    // A prefetch nobody read still owns a subprocess. Wait for it rather than
    // leaving a Go sidecar behind when the run ends.
    if let Some(prefetch) =
        crate::analysis_kernel::host::with_provider_host_session_mut(|session| {
            session.go_semantic_prefetch.take()
        })
    {
        prefetch.abandon();
    }

    if let Some(trip) = envelope.trip() {
        diagnostics.push(resource::budget_diagnostic(&trip));
    }

    let session = host_scope.take();
    Ok(ScheduledProviderResults {
        capability_support: session.capability_support,
        input_snapshot: session.input_snapshot,
        scc_closure: session.scc_closure,
        provider_tracker: tracker,
        provider_telemetry,
        provider_outputs,
        ts_package_capture: session.ts_package_capture,
    })
}

/// Where a run stands with the call-resolution cache (see [`call_cache`]).
enum CallCacheState {
    /// The run cannot use the cache.
    Inactive,
    /// An entry is stored under the run's key; it is restored when the cached
    /// providers' turn comes.
    Hit {
        directory: std::path::PathBuf,
        key: String,
    },
    /// The cached providers' facts are in the database; their recorded outcomes.
    Restored(BTreeMap<String, call_cache::CachedProvider>),
    /// The cached providers compute; their outcomes so far.
    Computing {
        directory: std::path::PathBuf,
        key: String,
        providers: Vec<call_cache::CachedProvider>,
        clean: bool,
    },
}

impl CallCacheState {
    /// Decides, once the Go syntax is known, whether the run will restore or
    /// compute; see [`call_cache::KEYED_UPSTREAM`] for why that is enough.
    fn decide(
        db: &AnalysisDb,
        input: &KernelInput<'_>,
        input_snapshot: &incremental::InputSnapshot,
        enabled_providers: &std::collections::BTreeSet<&'static str>,
        upstream_digests: &BTreeMap<&'static str, crate::analysis_api::Digest>,
    ) -> Self {
        let Some(directory) = call_cache::cache_dir(input.cache) else {
            return Self::Inactive;
        };
        if !call_cache::eligible(input.plan, db, enabled_providers) {
            return Self::Inactive;
        }
        let identity = go_semantic_run_identity(db, input, upstream_digests);
        let Some(key) = call_cache::entry_key(
            input_snapshot,
            upstream_digests,
            identity.as_deref(),
            &input.loaded.root,
            !db.skip_in_memory_digests(),
        ) else {
            return Self::Inactive;
        };
        if call_cache::has_entry(&directory, &key) {
            Self::Hit { directory, key }
        } else {
            Self::Computing {
                directory,
                key,
                providers: Vec::new(),
                clean: true,
            }
        }
    }

    fn will_restore(&self) -> bool {
        matches!(self, Self::Hit { .. })
    }

    /// At the first cached provider's turn: restores a stored entry, or falls
    /// back to computing when it cannot be used.
    fn restore_or_compute(self, db: &mut AnalysisDb) -> Self {
        let Self::Hit { directory, key } = self else {
            return self;
        };
        match call_cache::restore(db, &directory, &key) {
            Some(providers) => Self::Restored(
                providers
                    .into_iter()
                    .map(|provider| (provider.id.clone(), provider))
                    .collect(),
            ),
            None => Self::Computing {
                directory,
                key,
                providers: Vec::new(),
                clean: true,
            },
        }
    }

    /// Records a cached provider's outcome while computing, and stores the
    /// entry after the last one when every cached provider succeeded.
    fn observe(
        &mut self,
        db: &AnalysisDb,
        provider_id: &str,
        ready: bool,
        result: &ProviderRunResult,
    ) {
        let Self::Computing {
            directory,
            key,
            providers,
            clean,
        } = self
        else {
            return;
        };
        if !call_cache::CACHED_PROVIDERS.contains(&provider_id) {
            return;
        }
        match (&result.output_digest, &result.execution) {
            (Some(digest), crate::analysis_api::ProviderExecution::Succeeded) if ready => {
                providers.push(call_cache::CachedProvider {
                    id: provider_id.to_string(),
                    output_digest: digest.clone(),
                    diagnostics: result.diagnostics.clone(),
                });
            }
            _ => {
                if *clean {
                    tracing::debug!(
                        target: "polint::kernel::stage",
                        provider = provider_id,
                        "call-resolution cache entry not written: a cached provider did not succeed"
                    );
                }
                *clean = false;
            }
        }
        if Some(&provider_id) == call_cache::CACHED_PROVIDERS.last() && *clean {
            call_cache::persist(db, directory, key, std::mem::take(providers));
        }
    }
}

/// The identity of the semantic sidecar run this scan would make; see
/// [`crate::go::semantic::client::sidecar_run_identity`].
fn go_semantic_run_identity(
    db: &AnalysisDb,
    input: &KernelInput<'_>,
    upstream_digests: &BTreeMap<&'static str, crate::analysis_api::Digest>,
) -> Option<String> {
    let files = crate::go::lifecycle::go_files(db);
    let config = provider::go_semantic_request(input.plan, &input.loaded.root).apply(
        crate::go::lifecycle::GoAnalysisConfig::from_settings_files(
            &input.loaded.root,
            &input.loaded.config.languages.go,
            &files,
        )
        .ok()?,
    );
    let upstream = upstream_digests.get("polint.go.syntax")?.to_string();
    crate::go::semantic::client::sidecar_run_identity(&config, &upstream)
}

/// Starts the Go semantic sidecar the moment `polint.go.syntax` has fixed its
/// inputs.
///
/// The sidecar reads the working tree, not anything the kernel builds, so every
/// stage the schedule runs between `polint.go.syntax` and `polint.go.semantic`
/// is wall time the subprocess could have been using. The digest passed here is
/// the same one `polint.go.semantic` will ask `ProviderCtx::dependency_digest`
/// for, so a prefetch keyed on it answers the provider's question or is
/// discarded; see [`crate::go::semantic::prefetch`].
fn start_go_semantic_prefetch(
    db: &AnalysisDb,
    input: &KernelInput<'_>,
    upstream_digests: &BTreeMap<&'static str, crate::analysis_api::Digest>,
) {
    let upstream = upstream_digests
        .get("polint.go.syntax")
        .cloned()
        .unwrap_or_else(|| {
            crate::analysis_api::Digest::absent(
                crate::analysis_api::DigestKind::ProviderOutput,
                "polint.go.syntax",
            )
        });
    let prefetch = crate::go::semantic::prefetch::GoSemanticPrefetch::start(
        &input.loaded.root,
        &input.loaded.config.languages.go,
        db,
        input.cache.sidecar_cache_dir(),
        upstream.to_string(),
        &provider::go_semantic_request(input.plan, &input.loaded.root),
    );
    if prefetch.is_some() {
        crate::analysis_kernel::host::with_provider_host_session_mut(|session| {
            session.go_semantic_prefetch = prefetch;
        });
    }
}

fn provider_failure_outcome(
    stage: crate::analysis_api::ProviderFailureStage,
    reason: crate::analysis_api::ProviderFailureReason,
) -> (
    ProviderOutcomeStatus,
    ProviderFailureStage,
    ProviderFailureReason,
) {
    match (stage, reason) {
        (
            crate::analysis_api::ProviderFailureStage::Setup,
            crate::analysis_api::ProviderFailureReason::Unsupported,
        ) => (
            ProviderOutcomeStatus::Unsupported,
            ProviderFailureStage::Setup,
            ProviderFailureReason::Unsupported,
        ),
        (
            crate::analysis_api::ProviderFailureStage::Setup,
            crate::analysis_api::ProviderFailureReason::SetupMissing,
        ) => (
            ProviderOutcomeStatus::SetupMissing,
            ProviderFailureStage::Setup,
            ProviderFailureReason::SetupMissing,
        ),
        (
            crate::analysis_api::ProviderFailureStage::Execution,
            crate::analysis_api::ProviderFailureReason::ExecutionFailed,
        ) => (
            ProviderOutcomeStatus::Failed,
            ProviderFailureStage::Execution,
            ProviderFailureReason::ExecutionFailed,
        ),
        (
            crate::analysis_api::ProviderFailureStage::Validation,
            crate::analysis_api::ProviderFailureReason::ValidationRejected,
        ) => (
            ProviderOutcomeStatus::Failed,
            ProviderFailureStage::Validation,
            ProviderFailureReason::ValidationRejected,
        ),
        // ProviderExecution is a public data carrier, so keep malformed pairs
        // from entering the sealed tracker state. Treat them as execution
        // failures without certifying an output.
        _ => (
            ProviderOutcomeStatus::Failed,
            ProviderFailureStage::Execution,
            ProviderFailureReason::ExecutionFailed,
        ),
    }
}

pub(crate) struct AnalysisKernel;

pub(crate) struct KernelInput<'a> {
    pub(crate) loaded: &'a LoadedConfig,
    pub(crate) cache: &'a Cache,
    pub(crate) config_digest: &'a str,
    pub(crate) rule_digest: &'a str,
    pub(crate) plan: &'a AnalysisPlan,
    pub(crate) parallel: bool,
}

pub(crate) struct KernelOutput {
    pub(crate) db: AnalysisDb,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) capability_support: CapabilitySupportView,
    pub(crate) completeness: crate::core::CompletenessView,
    pub(crate) run_report: incremental::KernelRunReport,
    pub(crate) runtime_blocked_rules: BTreeSet<String>,
}

/// Whether a run may skip deep `FactMeta` rows and `InMemoryDerived` provider
/// output digests. Rule checks read typed fact tables, not those; they stay
/// eager whenever validation, the semantic store, or a local extension (whose
/// facts are deduplicated against native metadata rows) reads them.
fn deep_rule_check_fast_path_applies(
    rule_check: bool,
    validate_fact_metadata: bool,
    semantic_store_enabled: bool,
    extensions: &[crate::analysis_api::InputComponent],
) -> bool {
    rule_check
        && !validate_fact_metadata
        && !semantic_store_enabled
        && extensions
            .iter()
            .all(|component| component.status == crate::analysis_api::InputComponentStatus::Absent)
}

#[derive(Clone, Copy)]
enum ValidationMode {
    Default,
    #[cfg(test)]
    ForceEnabled,
    #[cfg(test)]
    ForceDisabled,
}

pub(crate) struct PackageKernelOutput {
    pub(crate) output: KernelOutput,
    #[cfg_attr(
        not(all(test, any(feature = "lang-typescript", feature = "eval"))),
        allow(dead_code)
    )]
    pub(crate) ts_capture: Option<crate::ts::semantic_graph_build::TsValueFlowProjectionCapture>,
}

/// Output of an isolated TS/JS package-graph build through `polint.semantic_graph`.
///
/// Separate from [`KernelOutput`] so a truncated export-only schedule never
/// fabricates a full rule-check kernel report.
#[cfg(feature = "lang-typescript")]
pub(crate) struct IsolatedPackageBuildOutput {
    pub(crate) db: AnalysisDb,
    pub(crate) ts_capture: crate::ts::semantic_graph_build::TsValueFlowProjectionCapture,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl AnalysisKernel {
    pub(crate) fn provider_manifests() -> &'static [ProviderManifest] {
        provider::provider_manifests()
    }

    pub(crate) fn run(input: KernelInput<'_>) -> anyhow::Result<KernelOutput> {
        Ok(Self::run_with(
            input,
            false,
            ValidationMode::Default,
            None,
            None,
            crate::ts::module_graph::TsResolverConfig::Conservative,
            false,
        )?
        .output)
    }

    /// Runs the kernel for an internal package-graph export, capturing
    /// pre-projection TS value flows without cloning them on normal runs.
    #[cfg_attr(
        not(all(test, any(feature = "lang-typescript", feature = "eval"))),
        allow(dead_code)
    )]
    pub(crate) fn run_for_package_graph(
        input: KernelInput<'_>,
    ) -> anyhow::Result<PackageKernelOutput> {
        Self::run_with(
            input,
            false,
            ValidationMode::Default,
            None,
            None,
            crate::ts::module_graph::TsResolverConfig::Conservative,
            true,
        )
    }

    /// Runs the kernel over an explicit set of root-relative file paths with an
    /// explicit TS/JS resolver configuration, without walking the repository.
    #[cfg_attr(
        not(all(test, any(feature = "lang-typescript", feature = "eval"))),
        allow(dead_code)
    )]
    pub(crate) fn run_with_explicit_files(
        input: KernelInput<'_>,
        explicit_paths: &[String],
        ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
        capture_ts_package_flows: bool,
    ) -> anyhow::Result<PackageKernelOutput> {
        Self::run_with(
            input,
            false,
            ValidationMode::Default,
            None,
            Some(explicit_paths),
            ts_resolver_config,
            capture_ts_package_flows,
        )
    }

    /// Runs an isolated TS/JS package-graph build over `explicit_paths` rooted at
    /// `loaded.root` without reading package-local config, models, extensions, or
    /// language sidecars, stopping after `polint.semantic_graph` capture.
    #[cfg(feature = "lang-typescript")]
    pub(crate) fn run_for_isolated_ts_package_build(
        loaded: &LoadedConfig,
        explicit_paths: &[String],
        ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
        parallel: bool,
    ) -> anyhow::Result<IsolatedPackageBuildOutput> {
        let (db, load_diagnostics) =
            crate::fs::load_explicit_analysis_files(loaded, explicit_paths, false)?;
        let loaded_paths: Vec<String> =
            db.files().iter().map(|f| f.relative_path.clone()).collect();
        if loaded_paths != explicit_paths {
            anyhow::bail!(
                "isolated package at {} loaded {} file(s) ({loaded_paths:?}) instead of expected {} selected file(s) ({explicit_paths:?})",
                loaded.root.display(),
                loaded_paths.len(),
                explicit_paths.len(),
            );
        }
        Self::run_isolated_ts_package_db(loaded, db, load_diagnostics, ts_resolver_config, parallel)
    }

    /// Runs an isolated TS/JS package-graph build reusing already-loaded `Arc<str>`
    /// source buffers from the outer DB with package-relative paths and fresh local IDs.
    #[cfg(feature = "lang-typescript")]
    pub(crate) fn run_for_isolated_ts_package_build_with_sources(
        loaded: &LoadedConfig,
        sources: &[(
            std::path::PathBuf,
            String,
            crate::internal_core::Language,
            Arc<str>,
            String,
        )],
        ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
        parallel: bool,
    ) -> anyhow::Result<IsolatedPackageBuildOutput> {
        let mut db = AnalysisDb::new();
        for (abs_path, rel_path, language, source, content_hash) in sources {
            db.add_source_file(
                abs_path.clone(),
                rel_path.clone(),
                *language,
                Arc::clone(source),
                content_hash.clone(),
            );
        }
        Self::run_isolated_ts_package_db(loaded, db, Vec::new(), ts_resolver_config, parallel)
    }

    #[cfg(feature = "lang-typescript")]
    fn run_isolated_ts_package_db(
        loaded: &LoadedConfig,
        db: AnalysisDb,
        diagnostics: Vec<Diagnostic>,
        ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
        parallel: bool,
    ) -> anyhow::Result<IsolatedPackageBuildOutput> {
        let (db, ts_capture, diagnostics) = Self::run_isolated_ts_providers(
            loaded,
            db,
            diagnostics,
            ts_resolver_config,
            parallel,
            "polint.semantic_graph",
        )?;
        let ts_capture = ts_capture.ok_or_else(|| {
            anyhow::anyhow!("isolated package build missing TS value-flow capture")
        })?;
        Ok(IsolatedPackageBuildOutput {
            db,
            ts_capture,
            diagnostics,
        })
    }

    /// The functions and calls of an isolated TS/JS package, without solving
    /// what the calls reach. Like a package-graph build it reads nothing of the
    /// package but the given files and its manifest.
    #[cfg(feature = "lang-typescript")]
    pub(crate) fn run_for_isolated_ts_calls(
        loaded: &LoadedConfig,
        files: &[String],
    ) -> anyhow::Result<AnalysisDb> {
        let (db, diagnostics) = crate::fs::load_explicit_analysis_files(loaded, files, false)?;
        let resolver = crate::ts::module_graph::TsResolverConfig::Conservative;
        let last = "polint.calls";
        let (db, _, _) =
            Self::run_isolated_ts_providers(loaded, db, diagnostics, resolver, true, last)?;
        Ok(db)
    }

    /// Runs the providers of an isolated package build up to and with `last`.
    #[cfg(feature = "lang-typescript")]
    fn run_isolated_ts_providers(
        loaded: &LoadedConfig,
        mut db: AnalysisDb,
        mut diagnostics: Vec<Diagnostic>,
        ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
        parallel: bool,
        last: &'static str,
    ) -> anyhow::Result<(
        AnalysisDb,
        Option<crate::ts::semantic_graph_build::TsValueFlowProjectionCapture>,
        Vec<Diagnostic>,
    )> {
        let plan = AnalysisPlan::from_capability_names(&["call_graph"]);
        let cache = Cache::new("", false);
        let input = KernelInput {
            loaded,
            cache: &cache,
            config_digest: "isolated-package-config",
            rule_digest: "isolated-package-rules",
            plan: &plan,
            parallel,
        };
        let enabled_providers = provider::providers_enabled_for_isolated_ts_package_build(last);
        let input_snapshot = Some(Arc::new(
            incremental::input_snapshot_from_run_inputs_with_options(
                loaded,
                &db,
                input.config_digest,
                input.rule_digest,
                plan.digest(),
                Self::provider_manifests(),
                true,
            ),
        ));
        let analysis_cache = crate::cache::CacheAnalysisCache::local_only(cache.clone());
        let ScheduledProviderResults {
            provider_tracker,
            ts_package_capture,
            ..
        } = run_scheduled_providers(
            &mut db,
            &input,
            input_snapshot,
            &enabled_providers,
            false,
            false,
            true,
            true,
            None,
            ts_resolver_config,
            &mut diagnostics,
            analysis_cache,
        )?;
        let outcomes = provider_tracker
            .seal(&ValidationDowngrades::default())
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let outcome = outcomes.iter().find(|outcome| outcome.provider_id == last);
        if !matches!(
            outcome.map(|o| o.status),
            Some(ProviderOutcomeStatus::Succeeded)
        ) {
            anyhow::bail!("isolated package build failed before the end of {last}: {outcome:?}");
        }
        Ok((db, ts_package_capture, diagnostics))
    }

    /// Runs the kernel for a rule check or review, whose readers after the run
    /// are the rules and the report. When the plan requests nothing past
    /// syntax and the metrics derived from it, the metadata of restored syntax
    /// facts and of metric facts is recorded only if validation or a syntax
    /// provider's fallback identity needs it (see
    /// [`AnalysisDb::defer_syntax_fact_metadata`]), and the go.syntax identity
    /// is the adapter's native digest rather than the canonical projection.
    pub(crate) fn run_for_rule_check(input: KernelInput<'_>) -> anyhow::Result<KernelOutput> {
        Ok(Self::run_with(
            input,
            true,
            ValidationMode::Default,
            None,
            None,
            crate::ts::module_graph::TsResolverConfig::Conservative,
            false,
        )?
        .output)
    }

    /// Runs the kernel for a `polint review` invocation.
    ///
    /// When `changed_only_changeset` is `Some` and the active plan, enabled
    /// provider closure, path contexts, and store settings all prove that
    /// loading only eligible non-deleted changed files is sufficient, the
    /// source stage validates and reads only those paths without walking the
    /// repository. Any broader request or ambiguity falls back to ordinary full
    /// discovery.
    pub(crate) fn run_for_review(
        input: KernelInput<'_>,
        changed_only_changeset: Option<&crate::core::ReviewChangeset>,
    ) -> anyhow::Result<KernelOutput> {
        Ok(Self::run_with(
            input,
            true,
            ValidationMode::Default,
            changed_only_changeset,
            None,
            crate::ts::module_graph::TsResolverConfig::Conservative,
            false,
        )?
        .output)
    }

    #[cfg(test)]
    fn run_for_rule_check_with_validation_for_test(
        input: KernelInput<'_>,
    ) -> anyhow::Result<KernelOutput> {
        Ok(Self::run_with(
            input,
            true,
            ValidationMode::ForceEnabled,
            None,
            None,
            crate::ts::module_graph::TsResolverConfig::Conservative,
            false,
        )?
        .output)
    }

    #[cfg(test)]
    fn run_for_rule_check_without_validation_for_test(
        input: KernelInput<'_>,
    ) -> anyhow::Result<KernelOutput> {
        Ok(Self::run_with(
            input,
            true,
            ValidationMode::ForceDisabled,
            None,
            None,
            crate::ts::module_graph::TsResolverConfig::Conservative,
            false,
        )?
        .output)
    }

    fn run_with(
        input: KernelInput<'_>,
        rule_check: bool,
        validation_mode: ValidationMode,
        changed_only_changeset: Option<&crate::core::ReviewChangeset>,
        explicit_paths: Option<&[String]>,
        ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
        capture_ts_package_flows: bool,
    ) -> anyhow::Result<PackageKernelOutput> {
        // A named package whose graph cannot be built is left out, and the run starts again
        // without it.
        let mut left_out = BTreeMap::new();
        loop {
            let known = left_out.len();
            let output = Self::run_without_packages(
                &input,
                rule_check,
                validation_mode,
                changed_only_changeset,
                explicit_paths,
                ts_resolver_config.clone(),
                capture_ts_package_flows,
                &mut left_out,
            )?;
            match output {
                Some(output) => return Ok(output),
                None if left_out.len() > known => {}
                None => anyhow::bail!("a named package could neither be analyzed nor left out"),
            }
        }
    }

    /// Runs without the packages in `left_out`, by where they are installed. Gives nothing
    /// when it found another one that has to be left out.
    #[expect(
        clippy::too_many_arguments,
        reason = "The arguments of one run, and the packages it does without."
    )]
    fn run_without_packages(
        input: &KernelInput<'_>,
        rule_check: bool,
        validation_mode: ValidationMode,
        changed_only_changeset: Option<&crate::core::ReviewChangeset>,
        explicit_paths: Option<&[String]>,
        ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
        capture_ts_package_flows: bool,
        left_out: &mut BTreeMap<String, String>,
    ) -> anyhow::Result<Option<PackageKernelOutput>> {
        let active_demand = input.plan.active_demand();
        let run_cross_file_analysis = active_demand.iter().any(|demand| demand.is_cross_file());
        let rule_scope =
            Self::rule_discovery_scope_with_cross_file(input.plan, run_cross_file_analysis);
        let mut enabled_providers = providers_enabled_by_demand(&active_demand);
        if !rule_check {
            enabled_providers.extend(providers_enabled_for_empty_plan());
        }
        let shallow_enabled = enabled_providers
            .iter()
            .all(|id| crate::analysis_plan::is_shallow_provider(id));
        let syntax_level_rule_check = rule_check && shallow_enabled;
        let validate_fact_metadata = match validation_mode {
            ValidationMode::Default => validation::fact_metadata_validation_enabled(),
            #[cfg(test)]
            ValidationMode::ForceEnabled => true,
            #[cfg(test)]
            ValidationMode::ForceDisabled => false,
        };
        let disposable_shallow_check = syntax_level_rule_check
            && !validate_fact_metadata
            && !input.cache.semantic_store_enabled();
        let syntax_restore_mask = if disposable_shallow_check {
            let derived = input
                .plan
                .syntax_restore_mask(&active_demand, &enabled_providers);
            let covered = input.plan.syntax_restore_mask_covers_active_rules(derived)
                && Self::syntax_restore_mask_covers_enabled_providers(derived, &enabled_providers);
            debug_assert!(
                covered,
                "derived SyntaxRestoreMask missed an active rule or enabled provider input"
            );
            if covered {
                derived
            } else {
                tracing::warn!(
                    target: "polint::kernel",
                    "derived syntax restore mask missed an active demand; falling back to full restore"
                );
                crate::analysis_plan::SyntaxRestoreMask::ALL
            }
        } else {
            crate::analysis_plan::SyntaxRestoreMask::ALL
        };
        let wants_call_graph = active_demand.contains(&FactDemand::CallGraph);
        #[cfg(feature = "lang-typescript")]
        let mut names_packages = false;
        #[cfg(feature = "lang-typescript")]
        let (
            selected_ts,
            discovered_non_ts,
            ts_exclude_set,
            selection_diagnostics,
            effective_ts_resolver_config,
            use_package_graphs,
        ) = if explicit_paths.is_none() {
            let selection_config =
                crate::ts::module_graph::selection::TsSelectionConfig::from_settings(
                    &input.loaded.config.languages.ts,
                )?;
            let named = selection_config.packages.as_ref();
            let use_package_graphs = selection_config.package_graphs
                // Without a graph of the app itself there is nothing to join.
                && !left_out.contains_key(".")
                && (wants_call_graph
                    || (named.is_some() && active_demand.contains(&FactDemand::DataFlow)))
                && !capture_ts_package_flows;
            let package_excludes = crate::fs::build_named_package_exclude_set(input.loaded)?;
            // The walk applies the patterns to the files of named packages; the load does not
            // apply them again.
            names_packages = named.is_some() && use_package_graphs;
            let packages = named.filter(|_| use_package_graphs).map(|names| {
                crate::ts::module_graph::selection::NamedPackages {
                    names,
                    excludes: package_excludes.as_ref(),
                    left_out,
                }
            });
            let resolver =
                if ts_resolver_config != crate::ts::module_graph::TsResolverConfig::Conservative {
                    ts_resolver_config
                } else if packages.is_some() {
                    crate::ts::module_graph::TsResolverConfig::WithPackages(Box::new(
                        selection_config.resolver.clone(),
                    ))
                } else {
                    selection_config.resolver.clone()
                };
            if selection_config.is_entry_driven() {
                let ts_exclude_set = crate::fs::build_ts_selection_exclude_set(input.loaded)?;
                let options = crate::ts::module_graph::selection::SelectionOptions {
                    workspace_excludes: ts_exclude_set.as_ref(),
                    packages,
                    implicit_app_include: None,
                    implicit_app_scope: None,
                    implicit_app_allowed_files: None,
                    omit_loose_node_modules: use_package_graphs,
                    collect_fingerprints: use_package_graphs,
                };
                let selected =
                    crate::ts::module_graph::selection::select_from_entries_with_options(
                        &input.loaded.root,
                        &selection_config.seeds,
                        &resolver,
                        &options,
                    )?;
                if !selected.unreadable_packages.is_empty() {
                    left_out.extend(selected.unreadable_packages);
                    return Ok(None);
                }
                let mut diags =
                    ts_selection_issue_diagnostics(&selected.issues, &selected.excluded_files);
                diags.extend(unread_package_diagnostics(&selected, left_out));
                (
                    Some(selected),
                    None,
                    ts_exclude_set.filter(|_| packages.is_none()),
                    diags,
                    resolver,
                    use_package_graphs,
                )
            } else if use_package_graphs {
                let discovered =
                    crate::fs::discover_workspace_files(input.loaded, rule_scope.as_ref())?;
                let mut non_ts = Vec::new();
                let mut implicit_seeds = Vec::new();
                let mut discovered_app_ts = BTreeSet::new();
                for file in discovered {
                    if crate::fs::is_ts_js_language(crate::core::Language::from_path(&file.path)) {
                        discovered_app_ts.insert(file.relative_path.clone());
                        implicit_seeds.push(
                            crate::ts::module_graph::selection::SelectionRoot::File(
                                file.relative_path,
                            ),
                        );
                    } else {
                        non_ts.push(file);
                    }
                }
                if implicit_seeds.is_empty() {
                    // No TS roots discovered: skip package-graph work without breaking Go.
                    (None, Some(non_ts), None, Vec::new(), resolver, false)
                } else {
                    let ts_exclude_set = crate::fs::build_ts_selection_exclude_set(input.loaded)?;
                    let app_include = input.loaded.include_set()?;
                    let options = crate::ts::module_graph::selection::SelectionOptions {
                        workspace_excludes: ts_exclude_set.as_ref(),
                        packages,
                        implicit_app_include: Some(&app_include),
                        implicit_app_scope: rule_scope.as_ref().map(|s| &s.glob_set),
                        implicit_app_allowed_files: Some(&discovered_app_ts),
                        omit_loose_node_modules: true,
                        collect_fingerprints: true,
                    };
                    let selected =
                        crate::ts::module_graph::selection::select_from_entries_with_options(
                            &input.loaded.root,
                            &implicit_seeds,
                            &resolver,
                            &options,
                        )?;
                    if !selected.unreadable_packages.is_empty() {
                        left_out.extend(selected.unreadable_packages);
                        return Ok(None);
                    }
                    let mut diags =
                        ts_selection_issue_diagnostics(&selected.issues, &selected.excluded_files);
                    diags.extend(unread_package_diagnostics(&selected, left_out));
                    (
                        Some(selected),
                        Some(non_ts),
                        ts_exclude_set.filter(|_| packages.is_none()),
                        diags,
                        resolver,
                        true,
                    )
                }
            } else {
                (None, None, None, Vec::new(), resolver, false)
            }
        } else {
            (None, None, None, Vec::new(), ts_resolver_config, false)
        };
        #[cfg(not(feature = "lang-typescript"))]
        let selected_ts: Option<()> = None;
        #[cfg(not(feature = "lang-typescript"))]
        let discovered_non_ts: Option<Vec<crate::fs::DiscoveredFile>> = None;
        #[cfg(not(feature = "lang-typescript"))]
        let selection_diagnostics: Vec<Diagnostic> = Vec::new();
        #[cfg(not(feature = "lang-typescript"))]
        let effective_ts_resolver_config = ts_resolver_config;
        #[cfg(not(feature = "lang-typescript"))]
        let use_package_graphs = false;
        let _ = (wants_call_graph, use_package_graphs);

        let eligible_changed_only_changeset = changed_only_changeset.filter(|_| {
            rule_check
                && explicit_paths.is_none()
                && selected_ts.is_none()
                && discovered_non_ts.is_none()
                && !input.cache.semantic_store_enabled()
                && input.loaded.config.path_contexts.pairs.is_empty()
                && !input.plan.requests_per_point_domain_facts()
                && input.plan.is_exclusively_changed_files()
                && enabled_providers.len() == 1
                && enabled_providers.contains("polint.source")
        });
        tracing::info!(
            target: "polint::kernel",
            demand_count = active_demand.len(),
            enabled_provider_count = enabled_providers.len(),
            shallow = shallow_enabled,
            changed_only = eligible_changed_only_changeset.is_some(),
            syntax_restore_masked = !syntax_restore_mask.is_all(),
            rule_scoped = rule_scope.is_some(),
            entry_selected = selected_ts.is_some(),
            "analysis kernel pipeline gate"
        );

        let share_syntax = input.cache.is_enabled()
            && enabled_providers
                .iter()
                .any(|id| crate::analysis_plan::is_syntax_provider(id));
        let load = || -> anyhow::Result<(AnalysisDb, Vec<Diagnostic>)> {
            if let Some(paths) = explicit_paths {
                return crate::fs::load_explicit_analysis_files(
                    input.loaded,
                    paths,
                    syntax_level_rule_check,
                );
            }
            #[cfg(feature = "lang-typescript")]
            if let Some(selected) = selected_ts.as_ref() {
                if let Some(non_ts) = discovered_non_ts {
                    return crate::fs::load_analysis_files_from_discovered_and_ts_selection(
                        input.loaded,
                        non_ts,
                        &selected.whole_source_files,
                        ts_exclude_set.as_ref(),
                        rule_scope.as_ref(),
                        syntax_level_rule_check,
                    );
                }
                return crate::fs::load_analysis_files_with_ts_selection(
                    input.loaded,
                    rule_scope.as_ref(),
                    &selected.whole_source_files,
                    ts_exclude_set.as_ref(),
                    syntax_level_rule_check,
                );
            }
            #[cfg(feature = "lang-typescript")]
            if let Some(non_ts) = discovered_non_ts {
                return crate::fs::load_analysis_files_from_discovered_and_ts_selection(
                    input.loaded,
                    non_ts,
                    &[],
                    ts_exclude_set.as_ref(),
                    rule_scope.as_ref(),
                    syntax_level_rule_check,
                );
            }
            if let Some(changeset) = eligible_changed_only_changeset {
                match crate::fs::load_changed_analysis_files_scoped_with_deferred_metadata(
                    input.loaded,
                    changeset,
                    rule_scope.as_ref(),
                    syntax_level_rule_check,
                )? {
                    crate::fs::ChangedOnlyLoadResult::Loaded {
                        db,
                        diagnostics,
                        #[cfg(test)]
                        stats,
                    } => {
                        #[cfg(test)]
                        {
                            CHANGED_ONLY_LOAD_CALLS.with(|count| count.set(count.get() + 1));
                            CHANGED_ONLY_SOURCE_READS
                                .with(|count| count.set(count.get() + stats.source_reads));
                        }
                        return Ok((*db, diagnostics));
                    }
                    crate::fs::ChangedOnlyLoadResult::FallbackToFullDiscovery => {
                        tracing::debug!(
                            target: "polint::kernel",
                            "changed-only loader fell back to full repository discovery"
                        );
                    }
                }
            }
            #[cfg(test)]
            FULL_DISCOVERY_LOAD_CALLS.with(|count| count.set(count.get() + 1));
            crate::fs::load_analysis_files_scoped_with_deferred_metadata(
                input.loaded,
                rule_scope.as_ref(),
                syntax_level_rule_check,
            )
        };
        let open_cache = || {
            if share_syntax {
                crate::cache::CacheAnalysisCache::new(input.cache.clone())
            } else {
                crate::cache::CacheAnalysisCache::local_only(input.cache.clone())
            }
        };
        let (loaded, analysis_cache) = if input.parallel && share_syntax {
            rayon::join(load, open_cache)
        } else {
            (load(), open_cache())
        };
        let (mut db, load_diagnostics) = loaded?;
        db.set_syntax_restore_mask(syntax_restore_mask);
        log_loaded_source_files(&db);
        #[cfg(feature = "lang-typescript")]
        db.set_follows_packages(
            names_packages && provider::graph_data_flow_requested(input.plan, &db),
        );

        #[cfg(feature = "lang-typescript")]
        let mut unbuilt = BTreeMap::new();
        #[cfg(feature = "lang-typescript")]
        let prepared_ts_package_projection = if use_package_graphs
            && enabled_providers.contains("polint.semantic_graph")
            && let Some(selected) = selected_ts.as_ref()
            // Where the packages are not named, joined graphs do not have the names of
            // library calls that flows read.
            && !(!crate::analysis_neutral::AnalysisHost::follows_packages(&db)
                && provider::graph_data_flow_requested(input.plan, &db)
                && crate::ts::constraints::platform::names_calls_for_flows(
                    selected.resolved_requests.keys().map(|(_, module, _)| module.as_str()),
                )) {
            let solver_budget = provider::solver_budget_from_loaded(input.loaded);
            package_graphs::prepare_ts_package_graph_projection(
                input.loaded,
                &db,
                selected,
                input.cache,
                &solver_budget,
                input.parallel,
                &mut unbuilt,
            )
        } else {
            None
        };
        #[cfg(feature = "lang-typescript")]
        if names_packages && !unbuilt.is_empty() {
            left_out.append(&mut unbuilt);
            return Ok(None);
        }
        #[cfg(not(feature = "lang-typescript"))]
        let prepared_ts_package_projection = None;

        let scope_diagnostics = if run_cross_file_analysis {
            rule_scope_narrower_than_analysis(input.plan, &db)
        } else {
            Vec::new()
        };

        let input_snapshot = if disposable_shallow_check {
            None
        } else {
            Some(Arc::new(incremental::input_snapshot_from_run_inputs(
                input.loaded,
                &db,
                input.config_digest,
                input.rule_digest,
                input.plan.digest(),
                Self::provider_manifests(),
            )))
        };
        if !shallow_enabled
            && let Some(snapshot) = input_snapshot.as_deref()
            && deep_rule_check_fast_path_applies(
                rule_check,
                validate_fact_metadata,
                input.cache.semantic_store_enabled(),
                &snapshot.extensions,
            )
        {
            db.enable_deep_rule_check_fast_path();
        }
        let mut diagnostics = load_diagnostics;
        diagnostics.extend(selection_diagnostics);
        diagnostics.extend(left_out.get(".").map(|why| {
            Diagnostic::info(
                SCOPE_RULE_ID.to_string(),
                "<workspace>",
                crate::diagnostics::TextRange::point(1, 1),
                format!(
                    "No package was analyzed for `[languages.ts] package_graphs`: the app itself \
                     cannot be joined with one: {why}."
                ),
            )
        }));
        diagnostics.extend(scope_diagnostics);
        debug_assert_eq!(
            scheduled_order(),
            Self::provider_manifests()
                .iter()
                .map(|manifest| manifest.id)
                .collect::<Vec<_>>(),
            "scheduled provider order must match declared manifest order"
        );
        debug_assert_eq!(
            scheduled_order_for_enabled(&enabled_providers),
            scheduled_order()
                .into_iter()
                .filter(|id| enabled_providers.contains(id))
                .collect::<Vec<_>>(),
        );

        let ScheduledProviderResults {
            capability_support,
            input_snapshot,
            scc_closure,
            provider_tracker,
            provider_telemetry,
            provider_outputs,
            ts_package_capture,
        } = run_scheduled_providers(
            &mut db,
            input,
            input_snapshot,
            &enabled_providers,
            syntax_level_rule_check,
            disposable_shallow_check,
            capture_ts_package_flows,
            false,
            prepared_ts_package_projection,
            effective_ts_resolver_config,
            &mut diagnostics,
            analysis_cache,
        )?;
        tracing::info!(target: "polint::kernel", "phase: metrics + derived done");

        let validation_downgrades = if validate_fact_metadata {
            // Validation reads every metadata row. A run that deferred source
            // or syntax metadata validates a copy with the rows recorded and
            // returns the database a release build returns, so a reader of
            // deferred metadata after the run trips `AnalysisDb::metadata_for`
            // in tests instead of passing them.
            let recorded;
            let validated = if db.deferred_syntax_metadata_len() > 0 {
                let mut copy = db.clone();
                copy.record_deferred_syntax_metadata();
                recorded = copy;
                &recorded
            } else {
                &db
            };
            let validation_report =
                validation::validate_fact_metadata(validated, Self::provider_manifests());
            diagnostics.extend(validation_report.iter().cloned());
            validation_report.downgrades()
        } else {
            ValidationDowngrades::default()
        };
        let provider_outcomes = provider_tracker
            .seal(&validation_downgrades)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let (runtime_blocked_rules, capability_diagnostics, unavailable_capabilities) =
            Self::runtime_capability_blockers(input.plan, &db, &provider_outcomes);
        diagnostics.extend(capability_diagnostics);
        db.set_unavailable_capabilities(unavailable_capabilities);
        db.finish_all_fact_meta_insertions();
        let store_config = store::StoreConfig::new(
            input.cache.semantic_store_path(),
            input.cache.semantic_store_enabled(),
        );
        let store_status = store::SemanticStore::maintain(&store_config);
        #[cfg(test)]
        let scc_closure_debug = scc_closure
            .as_ref()
            .and_then(|output| output.debug_snapshot.clone());
        let demand_query_trace = scc_closure
            .map(|output| output.demand_query_trace)
            .unwrap_or_default();
        let mut run_report = incremental::KernelRunReport::with_optional_input_snapshot(
            input_snapshot,
            provider_outcomes,
            provider_telemetry,
            demand_query_trace,
            store_status,
        );
        run_report.provider_outputs = provider_outputs;
        let completeness = completeness::view_from_run(
            input.plan,
            &db,
            &run_report.provider_outcomes,
            &diagnostics,
        );
        #[cfg(test)]
        let run_report = run_report.with_scc_closure_debug(scc_closure_debug);

        Ok(Some(PackageKernelOutput {
            output: KernelOutput {
                db,
                diagnostics,
                capability_support,
                completeness,
                run_report,
                runtime_blocked_rules,
            },
            ts_capture: ts_package_capture,
        }))
    }

    #[cfg(test)]
    pub(crate) fn missing_fact_metadata_for_test(db: &AnalysisDb) -> Vec<MissingFactMeta> {
        db.missing_fact_metadata()
    }

    #[cfg(test)]
    pub(crate) fn metadata_debug_json_for_test(db: &AnalysisDb) -> serde_json::Value {
        debug::metadata_debug_json_for_test(db)
    }

    #[cfg(all(test, feature = "eval"))]
    pub(crate) fn metadata_debug_json_for_output_for_test(
        output: &KernelOutput,
    ) -> serde_json::Value {
        debug::metadata_debug_json_with_demand_trace_for_test(
            &output.db,
            output.run_report.demand_query_trace(),
            output.run_report.scc_closure_debug(),
        )
    }

    #[cfg(test)]
    pub(crate) fn input_snapshot_json_for_test(output: &KernelOutput) -> serde_json::Value {
        let snapshot = output
            .run_report
            .input_snapshot()
            .expect("test run should have materialized InputSnapshot");
        serde_json::to_value(snapshot).expect("input snapshot should serialize")
    }

    #[cfg(test)]
    pub(crate) fn provider_output_report_for_test(
        output: &KernelOutput,
    ) -> Vec<incremental::ProviderOutputMeta> {
        output.run_report.provider_outputs.clone()
    }

    #[cfg(all(test, feature = "eval"))]
    pub(crate) fn semantic_store_schema_is_current_for_test(path: &std::path::Path) -> bool {
        store::current_schema_is_valid_for_test(path)
    }

    fn provider_output_for_with_optional_digest(
        provider_id: &'static str,
        db: &AnalysisDb,
        cache_stats: incremental::CacheStats,
        output_digest: Option<incremental::Digest>,
        publish_identity: bool,
    ) -> incremental::ProviderOutputMeta {
        let manifest = Self::provider_manifest(provider_id);
        let (output_digest, validation) = if !publish_identity {
            (
                incremental::Digest::absent(incremental::DigestKind::ProviderOutput, provider_id),
                "provider_failed",
            )
        } else {
            match output_digest {
                Some(output_digest) => (output_digest, "native_trusted"),
                None => (
                    incremental::provider_output_digest_from_manifest(
                        manifest,
                        &provider_output_summary_parts(db, manifest),
                    ),
                    "native_trusted",
                ),
            }
        };
        let mut meta =
            incremental::provider_output_from_manifest(manifest, output_digest, cache_stats);
        meta.validation = validation.to_string();
        meta
    }

    /// Union of every enabled rule's `files` scope as a [`crate::config::DiscoveryScope`],
    /// or `None` when the set cannot safely narrow discovery — i.e. cross-file analysis
    /// is active, there are no rules, or some rule has an empty `files` scope (which
    /// matches every file). Returning `None` falls back to full workspace discovery.
    pub(crate) fn rule_discovery_scope(
        plan: &AnalysisPlan,
    ) -> Option<crate::config::DiscoveryScope> {
        let run_cross_file_analysis = plan
            .active_demand()
            .iter()
            .any(|demand| demand.is_cross_file());
        Self::rule_discovery_scope_with_cross_file(plan, run_cross_file_analysis)
    }

    fn rule_discovery_scope_with_cross_file(
        plan: &AnalysisPlan,
        run_cross_file_analysis: bool,
    ) -> Option<crate::config::DiscoveryScope> {
        if run_cross_file_analysis {
            return None;
        }
        let rules = plan.rules();
        if rules.is_empty() {
            return None;
        }
        let mut patterns = Vec::new();
        for rule in rules {
            if rule.files.is_empty() {
                return None;
            }
            patterns.extend(rule.files.iter().cloned());
        }
        crate::config::DiscoveryScope::from_patterns(patterns).ok()
    }

    fn provider_manifest(provider_id: &str) -> &'static ProviderManifest {
        Self::provider_manifests()
            .iter()
            .find(|manifest| manifest.id == provider_id)
            .unwrap_or_else(|| panic!("missing provider manifest {provider_id}"))
    }

    /// The rules that cannot run because a capability they require did not
    /// succeed, their diagnostics, and every requested capability that is not
    /// available; a rule that requested one optionally runs without it.
    pub(crate) fn runtime_capability_blockers(
        plan: &AnalysisPlan,
        db: &AnalysisDb,
        outcomes: &[ProviderOutcome],
    ) -> (BTreeSet<String>, Vec<Diagnostic>, BTreeSet<String>) {
        let by_id = outcomes
            .iter()
            .map(|outcome| (outcome.provider_id.as_str(), outcome))
            .collect::<BTreeMap<_, _>>();
        let mut blocked_rules = BTreeSet::new();
        let mut diagnostics = Vec::new();
        let mut unavailable = BTreeSet::new();
        for rule in plan.rules() {
            if !rule.has_supported_hard_requirements(plan.support_view()) {
                for capability in &rule.requested_capabilities {
                    if plan.support_view().status_for(capability)
                        != Some(crate::core::CapabilitySupportStatus::Supported)
                    {
                        unavailable.insert(capability.clone());
                    }
                }
                continue;
            }
            for capability in &rule.requested_capabilities {
                if plan.support_view().status_for(capability)
                    != Some(crate::core::CapabilitySupportStatus::Supported)
                {
                    unavailable.insert(capability.clone());
                    continue;
                }
                let demands = rule.fact_demands_for_capability(capability);
                let providers =
                    Self::capability_providers_for_demand(capability, &demands, db, &by_id);
                let failed = providers
                    .into_iter()
                    .filter_map(|provider_id| by_id.get(provider_id).copied())
                    .filter(|outcome| outcome.status != ProviderOutcomeStatus::Succeeded)
                    .collect::<Vec<_>>();
                if failed.is_empty() {
                    if provider::unanswerable_without_typed_go_frontend(capability, plan, db)
                        && provider::go_types_unloaded(db)
                    {
                        unavailable.insert(capability.clone());
                        if !rule.optional_capabilities.contains(capability) {
                            blocked_rules.insert(rule.id.clone());
                            diagnostics
                                .push(typed_go_frontend_unloaded_diagnostic(&rule.id, capability));
                        }
                    }
                    continue;
                }
                unavailable.insert(capability.clone());
                if rule.optional_capabilities.contains(capability) {
                    continue;
                }
                blocked_rules.insert(rule.id.clone());
                let blockers = failed
                    .iter()
                    .flat_map(|outcome| match outcome.blockers.as_slice() {
                        [] => std::slice::from_ref(&outcome.provider_id),
                        blockers => blockers,
                    })
                    .cloned()
                    .collect::<BTreeSet<_>>();
                diagnostics.push(
                    Diagnostic::error(
                        "polint/capability",
                        "<workspace>",
                        TextRange::point(1, 1),
                        format!(
                            "Rule `{}` requested capability `{capability}`, but provider closure did not succeed.",
                            rule.id
                        ),
                    )
                    .with_evidence("rule", rule.id.clone())
                    .with_evidence("capability", capability.clone())
                    .with_evidence("status", failed[0].status.label())
                    .with_evidence("blockers", blockers.into_iter().collect::<Vec<_>>().join(",")),
                );
            }
        }
        (blocked_rules, diagnostics, unavailable)
    }

    pub(super) fn capability_providers_for_demand(
        capability: &str,
        demands: &BTreeSet<FactDemand>,
        db: &AnalysisDb,
        outcomes: &BTreeMap<&str, &ProviderOutcome>,
    ) -> Vec<&'static str> {
        let has_go = db
            .files()
            .iter()
            .any(|file| file.language == crate::core::Language::Go);
        let has_ts = db.files().iter().any(|file| file.language.is_ts_family());
        let mut providers = Vec::new();
        let mut push_unique = |provider_id: &'static str| {
            if !providers.contains(&provider_id) {
                providers.push(provider_id);
            }
        };
        for &demand in demands {
            match demand {
                FactDemand::SourceFiles | FactDemand::ChangedFiles => {
                    push_unique("polint.source");
                }
                FactDemand::Packages
                | FactDemand::GoTypeDecls
                | FactDemand::GoTests
                | FactDemand::BranchObligations => {
                    push_unique("polint.source");
                    push_unique("polint.go.syntax");
                }
                FactDemand::TsComponents | FactDemand::TsClasses | FactDemand::JsxAttributes => {
                    push_unique("polint.source");
                    push_unique("polint.ts.syntax");
                }
                FactDemand::Functions | FactDemand::Imports | FactDemand::CoarseSyntax => {
                    push_unique("polint.source");
                    push_unique("polint.go.syntax");
                    push_unique("polint.ts.syntax");
                }
                FactDemand::StringLiterals | FactDemand::Events => {
                    push_unique("polint.source");
                    if has_go {
                        push_unique("polint.go.syntax");
                    }
                    if has_ts {
                        push_unique("polint.ts.syntax");
                    }
                }
                FactDemand::FileMetrics
                | FactDemand::FunctionMetrics
                | FactDemand::ComplexityMetrics => {
                    push_unique("polint.metrics");
                }
                FactDemand::ResolvedImports | FactDemand::ModuleGraph => {
                    push_unique("polint.module_graph");
                }
                FactDemand::Symbols | FactDemand::References => {
                    push_unique("polint.symbol_graph");
                }
                FactDemand::Calls | FactDemand::ControlFlow | FactDemand::CallGraph => {
                    push_unique("polint.refined_calls");
                }
                FactDemand::GoTypes | FactDemand::Routes => {
                    push_unique("polint.go.semantic");
                }
                FactDemand::DataFlow => {
                    push_unique("polint.data_flow");
                }
                FactDemand::Evidence => {
                    push_unique("polint.evidence");
                }
            }
        }
        if capability == "events" {
            for (provider_id, has_rows) in [
                ("polint.calls", !db.call_sites().is_empty()),
                ("polint.refined_calls", !db.refined_call_edges().is_empty()),
            ] {
                if has_rows
                    && outcomes.get(provider_id).is_some_and(|outcome| {
                        outcome.status != ProviderOutcomeStatus::PlannedAbsent
                    })
                {
                    push_unique(provider_id);
                }
            }
        }
        providers
    }

    fn syntax_restore_mask_covers_enabled_providers(
        mask: crate::analysis_plan::SyntaxRestoreMask,
        enabled_providers: &std::collections::BTreeSet<&'static str>,
    ) -> bool {
        for &provider_id in enabled_providers {
            if !crate::analysis_plan::is_shallow_provider(provider_id) {
                if !mask.is_all() {
                    return false;
                }
                continue;
            }
            let manifest = Self::provider_manifest(provider_id);
            for &input in manifest.inputs {
                match input {
                    "workspace_config" | "file_discovery" | "source_files" => {}
                    syntax_input => {
                        let Some(required) =
                            provider::syntax_restore_mask_for_manifest_input(syntax_input)
                        else {
                            return mask.is_all();
                        };
                        if !mask.contains(required) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
}

fn typed_go_frontend_unloaded_diagnostic(rule_id: &str, capability: &str) -> Diagnostic {
    Diagnostic::error(
        "polint/capability",
        "<workspace>",
        TextRange::point(1, 1),
        format!(
            "Rule `{rule_id}` requested capability `{capability}`, but the typed Go frontend loaded no package: Go files outside every go.mod module root are not type-checked."
        ),
    )
    .with_evidence("rule", rule_id.to_string())
    .with_evidence("capability", capability.to_string())
    .with_evidence("status", ProviderOutcomeStatus::SetupMissing.label())
    .with_evidence("blockers", "polint.go.semantic")
}

fn provider_output_summary_parts(db: &AnalysisDb, manifest: &ProviderManifest) -> Vec<String> {
    struct SummaryRowMeta<'a> {
        payload_digest: &'a str,
        precision: crate::analysis_api::FactPrecision,
        validation: crate::analysis_api::ValidationStatus,
    }

    #[cfg(test)]
    if manifest.id == "polint.source" {
        SOURCE_SUMMARY_PROJECTION_CALLS.with(|count| count.set(count.get() + 1));
    }
    let mut parts = Vec::new();
    let mut push_row = |reference: FactRef, stable_key: &str, metadata: SummaryRowMeta<'_>| {
        parts.extend([
            format!("fact_family={}", reference.family.label()),
            format!("run_id={}", reference.run_id),
            format!("stable_key={stable_key}"),
            format!("payload_digest={}", metadata.payload_digest),
            format!("precision={:?}", metadata.precision),
            format!("validation={:?}", metadata.validation),
        ]);
    };
    for (reference, metadata) in db.fact_meta().rows().filter(|(_reference, metadata)| {
        metadata.producer_id == manifest.id || metadata.layer_id == manifest.id
    }) {
        push_row(
            reference,
            &db.resolve_stable_key(metadata.stable_key),
            SummaryRowMeta {
                payload_digest: &metadata.payload_digest,
                precision: metadata.precision,
                validation: metadata.validation,
            },
        );
    }
    if manifest.id == "polint.source" && db.has_deferred_source_file_metadata() {
        for row in db.deferred_source_file_metadata_rows() {
            push_row(
                row.reference,
                &row.stable_key,
                SummaryRowMeta {
                    payload_digest: &row.payload_digest,
                    precision: row.precision,
                    validation: row.validation,
                },
            );
        }
    }

    if parts.is_empty() {
        parts.push("fact_summary=empty".to_string());
    }
    parts.sort();
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_kernel::incremental::{CacheStats, INPUT_SNAPSHOT_SCHEMA_VERSION};
    use crate::config::load_config;
    use crate::core::{
        BranchObligation, ComplexityMetricFact, CoverageFact, DefinitionFact, DefinitionId,
        DefinitionKind, FileMetricFact, FunctionFact, FunctionId, FunctionMetricFact, ImportFact,
        ImportId, JsxAttributeFact, Language, ModuleEdge, ModuleEdgeId, ModuleEdgeKind, ModuleNode,
        ModuleNodeId, ModuleNodeKind, PackageFact, PackageId, ReferenceFact, ReferenceId,
        ReferenceKind, ResolutionPrecision, ResolutionStatus, ResolvedImportFact, ResolvedImportId,
        Span, StringLiteralFact, SymbolFact, SymbolId, SymbolKind, SymbolNamespace,
        SymbolPrecision, SymbolResolutionStatus, TestFact, TsClassFact, TsComponentFact,
    };
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    fn span(file: crate::core::FileId, start_byte: u32) -> Span {
        Span::new(
            file,
            start_byte,
            start_byte + 10,
            1,
            start_byte + 1,
            1,
            start_byte + 11,
        )
    }

    fn db_with_one_fact_from_every_current_family() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        let file = db.add_file(
            PathBuf::from("src/app.tsx"),
            "src/app.tsx".to_string(),
            "import React from 'react';\nexport function Button() { return <button aria-label=\"Save\">Save</button>; }\n".to_string(),
        );
        let package = db.push_package(PackageFact::new(
            PackageId::from_raw(99),
            file,
            "app".to_string(),
            span(file, 0),
            Language::Tsx,
        ));
        let function = db.push_function(FunctionFact::new(
            FunctionId::from_raw(99),
            file,
            "Button".to_string(),
            span(file, 27),
            Language::Tsx,
            false,
            true,
            1,
            vec!["React.createElement".to_string()],
        ));
        let import = db.push_import(ImportFact::new(
            ImportId::from_raw(99),
            file,
            None,
            "react".to_string(),
            span(file, 0),
            Language::Tsx,
        ));
        let branch = db.push_branch(BranchObligation::new(
            crate::core::BranchId::from_raw(99),
            Some(function),
            file,
            span(file, 40),
            "enabled".to_string(),
            "true".to_string(),
            false,
            "branch:key".to_string(),
        ));
        db.push_test(TestFact::new(
            file,
            Some(function),
            "TestButton".to_string(),
            span(file, 50),
            vec!["render".to_string()],
            1,
            0,
            Vec::new(),
            0,
        ));
        db.push_coverage(CoverageFact::new(branch, Some(true), "fixture".to_string()));
        db.push_ts_component(TsComponentFact::new(
            file,
            Some(function),
            "Button".to_string(),
            span(file, 27),
        ));
        db.push_ts_class(TsClassFact::new(
            file,
            "Dialog".to_string(),
            span(file, 61),
            true,
            false,
        ));
        db.push_string_literal(StringLiteralFact::new(
            file,
            "Save".to_string(),
            span(file, 88),
            Language::Tsx,
        ));
        db.push_jsx_attribute(JsxAttributeFact::new(
            file,
            "aria-label".to_string(),
            Some("Save".to_string()),
            span(file, 72),
        ));
        db.replace_module_graph_facts(
            vec![ResolvedImportFact::new(
                ResolvedImportId::from_raw(99),
                import,
                file,
                Some(ModuleNodeId::from_raw(1)),
                ResolutionStatus::Resolved,
                ResolutionPrecision::ExactFile,
                None,
            )],
            vec![
                ModuleNode::new(
                    ModuleNodeId::from_raw(99),
                    ModuleNodeKind::File,
                    "src/app.tsx".to_string(),
                    Some(file),
                    Some(package),
                    Some(Language::Tsx),
                ),
                ModuleNode::new(
                    ModuleNodeId::from_raw(100),
                    ModuleNodeKind::External,
                    "react".to_string(),
                    None,
                    None,
                    Some(Language::Tsx),
                ),
            ],
            vec![ModuleEdge::new(
                ModuleEdgeId::from_raw(99),
                ModuleNodeId::from_raw(0),
                ModuleNodeId::from_raw(1),
                Some(import),
                Some(ResolvedImportId::from_raw(0)),
                ModuleEdgeKind::Imports,
                ResolutionStatus::Resolved,
            )],
        );
        let interner = db.stable_key_interner();
        db.replace_symbol_graph_facts(
            vec![SymbolFact::new(
                SymbolId::from_raw(0),
                Language::Tsx,
                "Button".to_string(),
                "Button".to_string(),
                SymbolKind::Function,
                SymbolNamespace::Value,
                Some(file),
                Some(package),
                Some(ModuleNodeId::from_raw(0)),
                None,
                Some(span(file, 27)),
                true,
                interner.intern("symbol:Button".to_string()),
                SymbolPrecision::ExactLocal,
            )],
            vec![DefinitionFact::new(
                DefinitionId::from_raw(0),
                SymbolId::from_raw(0),
                Language::Tsx,
                "Button".to_string(),
                "Button".to_string(),
                DefinitionKind::Declaration,
                SymbolNamespace::Value,
                Some(file),
                Some(package),
                Some(ModuleNodeId::from_raw(0)),
                None,
                Some(span(file, 27)),
                true,
                true,
                interner.intern("definition:Button".to_string()),
                SymbolPrecision::ExactLocal,
            )],
            vec![ReferenceFact::new(
                ReferenceId::from_raw(0),
                Language::Tsx,
                "Button".to_string(),
                "Button".to_string(),
                ReferenceKind::Read,
                SymbolNamespace::Value,
                Some(file),
                Some(package),
                Some(ModuleNodeId::from_raw(0)),
                None,
                Some(span(file, 27)),
                Some(SymbolId::from_raw(0)),
                Vec::new(),
                interner.intern("reference:Button".to_string()),
                SymbolResolutionStatus::Resolved,
                SymbolPrecision::ExactLocal,
            )],
        );
        db.replace_metric_facts(
            vec![FileMetricFact::new(file, Language::Tsx, 2, 2, 100, 1)],
            vec![FunctionMetricFact::new(
                function,
                file,
                "Button".to_string(),
                span(file, 27),
                Language::Tsx,
                1,
                10,
            )],
            vec![ComplexityMetricFact::new(
                function,
                file,
                "Button".to_string(),
                span(file, 27),
                Language::Tsx,
                1,
            )],
        );
        db
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn rule_check_runs_defer_syntax_metadata_without_changing_results() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tif len(\"x\") > 0 {\n\t\tfmt.Println(\"hi\")\n\t}\n}\n",
        )
        .expect("write go");
        std::fs::write(
            temp.path().join("app.ts"),
            "import { x } from './x';\nexport function render(value: number) { return `${x}${value}`; }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan =
            AnalysisPlan::from_capability_names_for_test(&["syntax", "imports", "string_literals"]);
        let input = || KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        };
        let eager = AnalysisKernel::run(input()).expect("kernel runs");
        let mut deferred = AnalysisKernel::run_for_rule_check(input()).expect("kernel runs");

        assert_eq!(deferred.diagnostics, eager.diagnostics);
        assert_eq!(
            serde_json::to_string(deferred.db.functions()).expect("functions serialize"),
            serde_json::to_string(eager.db.functions()).expect("functions serialize")
        );
        assert_eq!(
            serde_json::to_string(deferred.db.imports()).expect("imports serialize"),
            serde_json::to_string(eager.db.imports()).expect("imports serialize")
        );
        assert_eq!(
            serde_json::to_string(deferred.db.string_literals()).expect("literals serialize"),
            serde_json::to_string(eager.db.string_literals()).expect("literals serialize")
        );
        // Validation ran on a recorded copy: the run returns what a release
        // build returns, restored syntax facts without their metadata rows.
        assert!(deferred.db.deferred_syntax_metadata_len() > 0);
        assert!(deferred.db.fact_meta().row_count() < eager.db.fact_meta().row_count());
        deferred.db.record_deferred_syntax_metadata();
        assert_eq!(
            deferred.db.fact_meta().row_count(),
            eager.db.fact_meta().row_count()
        );
    }

    /// A rule check whose only trigger capabilities are the metric ones keeps
    /// syntax metadata deferred, and the metric facts' metadata with it, on a
    /// cold cache and on a warm one, and nothing the rules or the report read
    /// changes. Once recorded, the metadata rows are the eager run's.
    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn metrics_rule_checks_defer_metadata_without_changing_results() {
        fn json<T: serde::Serialize>(facts: &[T]) -> String {
            serde_json::to_string(facts).expect("facts serialize")
        }
        fn metadata_rows(db: &AnalysisDb) -> Vec<(FactRef, String, FactMeta)> {
            db.fact_meta()
                .rows()
                .map(|(reference, metadata)| {
                    let key = db.resolve_stable_key(metadata.stable_key).to_string();
                    (reference, key, metadata.clone())
                })
                .collect()
        }
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tif len(\"x\") > 0 {\n\t\tfmt.Println(\"hi\")\n\t}\n}\n",
        )
        .expect("write go");
        std::fs::write(
            temp.path().join("app.ts"),
            "import { x } from './x';\nexport function render(value: number) {\n  if (value > 1) { return `${x}${value}`; }\n  return x;\n}\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let disabled = Cache::new("", false);
        let warm = Cache::new(temp.path().join(".polint/cache/analysis"), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&[
            "syntax",
            "imports",
            "string_literals",
            "file_metrics",
            "function_metrics",
            "complexity_metrics",
        ]);
        let run = |cache: &Cache, rule_check: bool| {
            let input = KernelInput {
                loaded: &loaded,
                cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            };
            if rule_check {
                AnalysisKernel::run_for_rule_check(input)
            } else {
                AnalysisKernel::run(input)
            }
            .expect("kernel runs")
        };
        let _prime = run(&warm, false);

        for (label, cache) in [("cold", &disabled), ("warm", &warm)] {
            let eager = run(cache, false);
            let mut deferred = run(cache, true);

            assert_eq!(deferred.diagnostics, eager.diagnostics, "{label}");
            for (family, deferred_facts, eager_facts) in [
                (
                    "functions",
                    json(deferred.db.functions()),
                    json(eager.db.functions()),
                ),
                (
                    "imports",
                    json(deferred.db.imports()),
                    json(eager.db.imports()),
                ),
                (
                    "string literals",
                    json(deferred.db.string_literals()),
                    json(eager.db.string_literals()),
                ),
                (
                    "file metrics",
                    json(deferred.db.file_metrics()),
                    json(eager.db.file_metrics()),
                ),
                (
                    "function metrics",
                    json(deferred.db.function_metrics()),
                    json(eager.db.function_metrics()),
                ),
                (
                    "complexity metrics",
                    json(deferred.db.complexity_metrics()),
                    json(eager.db.complexity_metrics()),
                ),
            ] {
                assert_eq!(deferred_facts, eager_facts, "{label}: {family}");
            }
            assert!(!eager.db.function_metrics().is_empty(), "{label}");
            // Rule checks schedule only the providers demanded by active rule
            // views (`polint.module_graph` and `polint.symbol_graph` remain
            // `PlannedAbsent`), whereas `AnalysisKernel::run` preserves legacy
            // baseline seeds. Every other provider outcome except
            // `polint.go.syntax` (kept native) and `polint.metrics` (derived
            // directly in memory on syntax-level checks) must match exactly.
            let outcomes = |output: &KernelOutput| {
                output
                    .run_report
                    .provider_outcomes
                    .iter()
                    .filter(|outcome| {
                        !matches!(
                            outcome.provider_id.as_str(),
                            "polint.go.syntax"
                                | "polint.metrics"
                                | "polint.module_graph"
                                | "polint.symbol_graph"
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
            assert_eq!(outcomes(&deferred), outcomes(&eager), "{label}");
            for baseline_only in ["polint.module_graph", "polint.symbol_graph"] {
                assert_eq!(
                    deferred
                        .run_report
                        .provider_outcomes
                        .iter()
                        .find(|outcome| outcome.provider_id == baseline_only)
                        .map(|outcome| outcome.status),
                    Some(ProviderOutcomeStatus::PlannedAbsent),
                    "{label}: rule check leaves unrequested {baseline_only} planned-absent"
                );
                assert_eq!(
                    eager
                        .run_report
                        .provider_outcomes
                        .iter()
                        .find(|outcome| outcome.provider_id == baseline_only)
                        .map(|outcome| outcome.status),
                    Some(ProviderOutcomeStatus::Succeeded),
                    "{label}: AnalysisKernel::run preserves baseline {baseline_only}"
                );
            }
            assert_eq!(
                deferred
                    .run_report
                    .provider_outcomes
                    .iter()
                    .find(|outcome| outcome.provider_id == "polint.metrics")
                    .map(|outcome| outcome.status),
                Some(ProviderOutcomeStatus::Succeeded),
                "{label}"
            );
            // The rows the report prints for demanded providers, less the wall
            // time two runs never share.
            let report_rows = |output: &KernelOutput| {
                provider_outcome_rows(
                    &output.run_report.provider_outcomes,
                    &output.run_report.provider_telemetry,
                )
                .into_iter()
                .filter(|row| {
                    !matches!(
                        row.provider_id.as_str(),
                        "polint.module_graph" | "polint.symbol_graph"
                    )
                })
                .map(|mut row| {
                    row.elapsed_ms = None;
                    if row.provider_id == "polint.metrics" {
                        row.cache = None;
                    }
                    row
                })
                .collect::<Vec<_>>()
            };
            assert_eq!(report_rows(&deferred), report_rows(&eager), "{label}");
            assert_eq!(deferred.completeness, eager.completeness, "{label}");

            // Validation ran on a recorded copy: the run returns what a release
            // build returns, restored facts without their metadata rows.
            assert!(deferred.db.deferred_syntax_metadata_len() > 0, "{label}");
            assert_eq!(
                deferred
                    .db
                    .fact_meta()
                    .family_rows(FactFamily::ComplexityMetric)
                    .count(),
                0,
                "{label}"
            );
            deferred.db.record_deferred_syntax_metadata();
            assert_eq!(
                metadata_rows(&deferred.db),
                metadata_rows(&eager.db),
                "{label}"
            );
        }
    }

    /// Runs a syntax-only rule check over a repository holding one source file.
    ///
    /// The syntax provider of the absent language restores nothing and has no
    /// native identity, so it takes the fallback digest. That fallback must not
    /// record the rows the other provider deferred before it, nor switch deferral
    /// off for the provider that runs after it: either way the returned database
    /// would carry every metadata row, and the rule check would pay for all of it.
    #[cfg(any(feature = "lang-go", feature = "lang-typescript"))]
    fn assert_single_language_rule_check_keeps_metadata_deferred(path: &str, source: &str) {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join(path), source).expect("write source");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan =
            AnalysisPlan::from_capability_names_for_test(&["syntax", "imports", "string_literals"]);
        let output = AnalysisKernel::run_for_rule_check(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel runs");

        assert!(
            output.db.deferred_syntax_metadata_len() > 0,
            "a rule check over only {path} recorded its deferred syntax metadata"
        );
    }

    #[cfg(feature = "lang-go")]
    #[test]
    fn go_only_rule_checks_keep_syntax_metadata_deferred() {
        assert_single_language_rule_check_keeps_metadata_deferred(
            "main.go",
            "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hi\")\n}\n",
        );
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn typescript_only_rule_checks_keep_syntax_metadata_deferred() {
        assert_single_language_rule_check_keeps_metadata_deferred(
            "app.ts",
            "import { x } from './x';\nexport function render(value: number) { return `${x}${value}`; }\n",
        );
    }

    #[cfg(feature = "lang-go")]
    #[test]
    fn syntax_level_rule_checks_keep_the_native_go_syntax_identity() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hi\")\n}\n",
        )
        .expect("write go");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let run = |plan: &AnalysisPlan, rule_check: bool| {
            let input = KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan,
                parallel: false,
            };
            let output = if rule_check {
                AnalysisKernel::run_for_rule_check(input)
            } else {
                AnalysisKernel::run(input)
            }
            .expect("kernel runs");
            let identity = output
                .run_report
                .provider_outcomes
                .iter()
                .find(|outcome| outcome.provider_id == "polint.go.syntax")
                .and_then(|outcome| outcome.output_identity.clone())
                .expect("go.syntax succeeds")
                .output_digest;
            let native = output
                .run_report
                .provider_outputs
                .iter()
                .find(|row| row.provider_id == "polint.go.syntax")
                .expect("go.syntax output row")
                .output_digest
                .clone();
            let canonical = go_syntax_projection::CanonicalGoSyntaxOutput::from_db(&output.db, &[])
                .expect("projection")
                .digest();
            (identity, native, canonical)
        };
        let syntax = AnalysisPlan::from_capability_names_for_test(&["syntax"]);
        let metrics = AnalysisPlan::from_capability_names_for_test(&["syntax", "function_metrics"]);
        let module_graph =
            AnalysisPlan::from_capability_names_for_test(&["syntax", "module_graph"]);

        for plan in [&syntax, &metrics] {
            let (identity, native, canonical) = run(plan, true);
            assert_eq!(identity, native);
            assert_ne!(identity, canonical);
        }
        for (plan, rule_check) in [
            (&syntax, false),
            (&metrics, false),
            (&module_graph, true),
            (&module_graph, false),
        ] {
            let (identity, _, canonical) = run(plan, rule_check);
            assert_eq!(identity, canonical);
        }
    }

    #[test]
    fn run_with_empty_plan_returns_empty_db_and_plan_support() {
        let temp = tempfile::tempdir().expect("tempdir");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run on an empty repo");

        assert!(output.db.files().is_empty());
        assert!(output.diagnostics.is_empty());
        assert_eq!(&output.capability_support, plan.support_view());
    }

    mod semantic_store {
        use super::*;

        #[test]
        fn disabled_full_kernel_run_is_filesystem_free_and_records_status() {
            let temp = tempfile::tempdir().expect("temp directory");
            let loaded = load_config(temp.path()).expect("default config loads");
            let cache = Cache::default_for_repo(temp.path(), true);
            let store_path = cache.semantic_store_path();
            let plan = AnalysisPlan::empty();

            let output = AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("kernel should run");

            assert_eq!(output.run_report.store_status(), &StoreStatus::Disabled);
            assert!(!store_path.exists());
            assert!(!store_path.parent().expect("store directory").exists());
        }

        #[test]
        fn enabled_maintenance_runs_after_validated_fact_finalization() {
            let temp = tempfile::tempdir().expect("temp directory");
            std::fs::write(temp.path().join("main.go"), "package main\n").expect("write source");
            let loaded = load_config(temp.path()).expect("default config loads");
            let cache =
                Cache::default_for_repo(temp.path(), true).with_semantic_store_enabled_for_test();
            let store_path = cache.semantic_store_path();
            let plan = AnalysisPlan::empty();

            let output = AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("kernel should run");

            assert!(AnalysisKernel::missing_fact_metadata_for_test(&output.db).is_empty());
            assert_eq!(output.run_report.store_status(), &StoreStatus::Ready);
            assert!(store_path.is_file());
        }
    }

    /// Runs the kernel over a temporary tree holding `files`.
    #[cfg(feature = "lang-go")]
    fn run_tree_for_domain_test(files: &[(&str, &str)], plan: &AnalysisPlan) -> KernelOutput {
        let temp = tempfile::tempdir().expect("temp directory");
        for (path, text) in files {
            std::fs::write(temp.path().join(path), text).expect("write source");
        }
        let loaded = load_config(temp.path()).expect("default config loads");
        AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &Cache::new("", false),
            config_digest: "config",
            rule_digest: "rules",
            plan,
            parallel: false,
        })
        .expect("kernel should run")
    }

    #[cfg(feature = "lang-go")]
    const DOMAIN_TEST_GO: &[(&str, &str)] = &[
        ("go.mod", "module example.com/domains\n\ngo 1.22\n"),
        (
            "main.go",
            "package main\n\nfunc sink(value int) int { return value + 1 }\n\nfunc branch(ready bool) int {\n\tif ready {\n\t\treturn sink(1)\n\t}\n\tpanic(\"never\")\n}\n\nfunc main() { branch(true) }\n",
        ),
    ];

    #[cfg(feature = "lang-go")]
    fn per_operation_domain_facts(output: &KernelOutput) -> usize {
        use crate::analysis_neutral::domains::facts::DomainLocation;
        output
            .db
            .abstract_domain_observations()
            .iter()
            .filter(|row| {
                matches!(
                    row.location,
                    DomainLocation::BeforeOperation | DomainLocation::AfterOperation
                )
            })
            .count()
    }

    /// A summary as the domain test compares it: keys as text, then its fields.
    #[cfg(feature = "lang-go")]
    type SummaryRow = (
        String,
        String,
        crate::analysis_neutral::summaries::facts::SummaryDomainKind,
        crate::analysis_neutral::summaries::facts::SummaryStatus,
        crate::analysis_neutral::summaries::facts::SummaryPrecision,
        crate::analysis_neutral::summaries::facts::SummaryProvenance,
        String,
        Vec<crate::analysis_neutral::summaries::facts::SummaryFlowEdge>,
    );

    #[cfg(feature = "lang-go")]
    fn summary_rows(output: &KernelOutput) -> Vec<SummaryRow> {
        let interner = output.db.stable_key_interner();
        output
            .db
            .summary_facts()
            .iter()
            .map(|fact| {
                (
                    interner.resolve(fact.callable_stable_key).to_string(),
                    interner.resolve(fact.stable_key).to_string(),
                    fact.domain,
                    fact.status,
                    fact.precision,
                    fact.provenance,
                    fact.payload_digest.clone(),
                    fact.tito_flows.clone(),
                )
            })
            .collect()
    }

    /// Asserts the compact domain materialization for `plan` over `files`: no
    /// per-operation states unless asked for, and the same summaries either way.
    #[cfg(feature = "lang-go")]
    fn assert_compact_domains(files: &[(&str, &str)], plan: AnalysisPlan, capability: &str) {
        assert!(!plan.requests_per_point_domain_facts());
        let compact = run_tree_for_domain_test(files, &plan);
        let full = run_tree_for_domain_test(files, &plan.with_per_point_domain_facts());
        assert_eq!(
            per_operation_domain_facts(&compact),
            0,
            "`{capability}` must not materialize per-operation domain states"
        );
        assert!(
            per_operation_domain_facts(&full) > 0,
            "an explicit per-point request must still get per-operation states"
        );
        assert!(!compact.db.summary_facts().is_empty());
        assert_eq!(
            summary_rows(&compact),
            summary_rows(&full),
            "`{capability}` summaries must not depend on the domain materialization"
        );
    }

    /// Control flow gets the compact domain materialization: the summaries read
    /// only entry reachability, and the per-point states were most of a deep
    /// run's time and memory. The summaries a rule sees must not depend on the
    /// choice. Call resolution reads no summary and gets no domain facts at all,
    /// and neither does data flow over Go alone, which the taint solver answers
    /// over the typed frontend's flow programs.
    #[cfg(feature = "lang-go")]
    #[test]
    fn deep_capabilities_get_compact_domain_facts_unless_per_point_states_are_requested() {
        let calls = AnalysisPlan::from_capability_names_for_test(&["calls"]);
        let calls_run = run_tree_for_domain_test(DOMAIN_TEST_GO, &calls);
        if !crate::go::semantic::process::typed_frontend_loaded_for_tests(&calls_run.db) {
            eprintln!("skipping: the typed Go frontend loaded no package here");
            return;
        }
        assert!(calls_run.db.abstract_domain_observations().is_empty());
        assert!(calls_run.db.summary_facts().is_empty());
        assert!(
            per_operation_domain_facts(&run_tree_for_domain_test(
                DOMAIN_TEST_GO,
                &calls.with_per_point_domain_facts()
            )) > 0
        );

        let control = AnalysisPlan::from_capability_names_for_test(&["control_flow"]);
        assert_compact_domains(DOMAIN_TEST_GO, control, "control_flow");

        let dataflow = AnalysisPlan::from_capability_names_for_test(&["dataflow"]);
        let go_only = run_tree_for_domain_test(DOMAIN_TEST_GO, &dataflow);
        assert!(go_only.db.abstract_domain_observations().is_empty());
        assert!(go_only.db.summary_facts().is_empty());
        assert!(
            go_only.db.go_flow_program().is_some(),
            "Go data flow reads the typed frontend's flow programs"
        );
    }

    /// Data flow over a language the taint solver does not answer still builds
    /// the value-flow graph from compact domains and summaries.
    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn graph_data_flow_gets_compact_domain_facts_unless_per_point_states_are_requested() {
        let mut files = DOMAIN_TEST_GO.to_vec();
        files.push((
            "app.ts",
            "export function handler(token: string): string {\n  return token;\n}\n",
        ));
        let dataflow = AnalysisPlan::from_capability_names_for_test(&["dataflow"]);
        assert_compact_domains(&files, dataflow, "dataflow");
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn loop_bodies_stay_reachable_under_a_constant_true_condition() {
        let temp = tempfile::tempdir().expect("temp directory");
        std::fs::write(
            temp.path().join("go.mod"),
            "module example.com/loops\n\ngo 1.22\n",
        )
        .expect("write go.mod");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\n\nfunc sink(value int) {}\n\nfunc loopFlow() {\n\tready := true\n\tfor ready {\n\t\tsink(1)\n\t}\n}\n\nfunc main() { loopFlow() }\n",
        )
        .expect("write Go source");
        std::fs::write(
            temp.path().join("app.ts"),
            "function sink(value: number) {}\n\nexport function loopFlow() {\n  const ready = true;\n  while (ready) {\n    sink(1);\n  }\n}\n\nexport function doFlow() {\n  const ready = true;\n  do {\n    sink(2);\n  } while (ready);\n}\n",
        )
        .expect("write TypeScript source");
        let loaded = load_config(temp.path()).expect("default config loads");
        // The assertion reads the state after each call, which only the
        // per-point materialization records.
        let plan = AnalysisPlan::from_capability_names_for_test(&["dataflow"])
            .with_per_point_domain_facts();

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &Cache::new("", false),
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");
        assert!(
            output.db.abstract_domain_observations().iter().any(|row| {
                row.location
                    == crate::analysis_neutral::domains::facts::DomainLocation::AfterOperation
            }),
            "the fixture must materialize per-operation states"
        );

        // A loop body is lowered into the block its branch reaches on the
        // `false` edge, so binding the loop condition would refine the body with
        // the loop-exit assumption and retract every block behind it.
        let call_operations = output
            .db
            .mir_operations()
            .iter()
            .filter(|operation| {
                matches!(
                    operation.kind,
                    crate::analysis_neutral::mir_op::MirOperationKind::Call { .. }
                )
            })
            .map(|operation| operation.id)
            .collect::<BTreeSet<_>>();
        assert!(!call_operations.is_empty(), "fixture should lower calls");

        let unreachable_calls = output
            .db
            .abstract_domain_observations()
            .iter()
            .filter(|row| {
                row.slot == crate::analysis_neutral::domains::facts::DomainSlot::Reachability
                    && row
                        .operation
                        .is_some_and(|operation| call_operations.contains(&operation))
                    && matches!(
                        &row.value,
                        crate::analysis_neutral::domains::facts::DomainValue::Label(label)
                            if label == "unreachable"
                    )
            })
            .count();
        assert_eq!(
            unreachable_calls,
            0,
            "{:#?}",
            output.db.abstract_domain_observations()
        );
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn scheduled_deep_provider_stack_has_complete_valid_metadata() {
        let temp = tempfile::tempdir().expect("temp directory");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\n\nfunc main() { println(\"hello\") }\n",
        )
        .expect("write Go source");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function app(value: string) { return value; }\napp(\"hello\");\n",
        )
        .expect("write TypeScript source");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["dataflow", "evidence"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("scheduled deep provider stack should run");

        for provider_id in [
            "polint.semantic_mir",
            "polint.cfg",
            "polint.calls",
            "polint.identity",
            "polint.abstract_domains",
            "polint.entrypoints",
            "polint.reachability",
            "polint.semantic_graph",
            "polint.solver",
            "polint.refined_calls",
            "polint.data_flow",
            "polint.evidence",
        ] {
            let outcome = output
                .run_report
                .provider_outcomes
                .iter()
                .find(|row| row.provider_id == provider_id)
                .unwrap_or_else(|| panic!("missing scheduled provider outcome {provider_id}"));
            assert_eq!(
                outcome.status,
                ProviderOutcomeStatus::Succeeded,
                "scheduled provider {provider_id} did not succeed: {outcome:?}"
            );
        }

        let missing = AnalysisKernel::missing_fact_metadata_for_test(&output.db);
        assert!(
            missing.is_empty(),
            "unexpected missing metadata: {missing:?}"
        );

        let report = validation::validate_fact_metadata(&output.db, provider::provider_manifests());
        assert!(
            report.is_empty(),
            "unexpected metadata diagnostics: {report:#?}"
        );
    }

    #[test]
    fn kernel_run_respects_fact_metadata_validation_gate() {
        let temp = tempfile::tempdir().expect("temp directory");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();
        let before = validation::fact_metadata_validation_call_count_for_test();
        let enabled = validation::fact_metadata_validation_enabled();

        AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        let after = validation::fact_metadata_validation_call_count_for_test();
        if enabled {
            assert!(
                after > before,
                "gated kernel path must call validate_fact_metadata when enabled"
            );
        } else {
            assert_eq!(
                after, before,
                "gated kernel path must skip validate_fact_metadata when disabled"
            );
        }
    }

    mod semantic_store_check_parity {
        use super::*;
        use crate::diagnostics::{
            ColorChoice, JsonReportMeta, OutputFormat, RenderOpts, Severity, render,
            sort_diagnostics,
        };

        #[derive(Clone, Copy)]
        enum StoreMode {
            Disabled,
            Enabled,
            Corrupt,
            Future,
            Invalid,
            Busy,
        }

        fn run_mode(mode: StoreMode) -> (String, u8, StoreStatus) {
            let temp = tempfile::tempdir().expect("temp directory");
            std::fs::write(
                temp.path().join("main.go"),
                "package main\n\nfunc main() { println(\"hello\") }\n",
            )
            .expect("write source");
            let loaded = load_config(temp.path()).expect("default config loads");
            let cache = Cache::default_for_repo(temp.path(), true);
            let cache = if matches!(mode, StoreMode::Disabled) {
                cache
            } else {
                cache.with_semantic_store_enabled_for_test()
            };
            let path = cache.semantic_store_path();
            let config = store::StoreConfig::new(&path, true);

            let mut corrupt_before = None;
            let mut fixture_before = None;
            let mut held_writer = None;
            match mode {
                StoreMode::Disabled | StoreMode::Enabled => {}
                StoreMode::Corrupt => {
                    std::fs::create_dir_all(path.parent().expect("store directory"))
                        .expect("create store directory");
                    let bytes = b"parity corrupt sqlite bytes".to_vec();
                    std::fs::write(&path, &bytes).expect("write corrupt fixture");
                    corrupt_before = Some(bytes);
                }
                StoreMode::Future => {
                    std::fs::create_dir_all(path.parent().expect("store directory"))
                        .expect("create store directory");
                    store::install_future_fixture_for_test(&path).expect("install future fixture");
                    fixture_before = Some(
                        store::fixture_snapshot_for_test(&path).expect("snapshot future fixture"),
                    );
                }
                StoreMode::Invalid => {
                    std::fs::create_dir_all(path.parent().expect("store directory"))
                        .expect("create store directory");
                    store::install_invalid_fixture_for_test(&path)
                        .expect("install invalid fixture");
                    fixture_before = Some(
                        store::fixture_snapshot_for_test(&path).expect("snapshot invalid fixture"),
                    );
                }
                StoreMode::Busy => {
                    assert_eq!(store::SemanticStore::maintain(&config), StoreStatus::Ready);
                    fixture_before = Some(
                        store::fixture_snapshot_for_test(&path).expect("snapshot current fixture"),
                    );
                    held_writer = Some(
                        store::hold_writer_connection_for_test(&path).expect("hold writer lease"),
                    );
                }
            }

            let plan = AnalysisPlan::empty();
            let mut output = AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("kernel run");
            let status = output.run_report.store_status().clone();
            sort_diagnostics(&mut output.diagnostics);
            let exit_code = u8::from(
                output
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.severity.is_at_least(Severity::Warn)),
            );
            let json = render(
                OutputFormat::Json,
                &output.diagnostics,
                RenderOpts {
                    json: JsonReportMeta {
                        tool_name: "polint",
                        tool_version: env!("CARGO_PKG_VERSION"),
                    },
                    color: ColorChoice::Never,
                    sources: None,
                    rule_execution: &[],
                    run_summary: crate::diagnostics::EMPTY_RUN_SUMMARY,
                    include_timings: false,
                },
            );

            if let Some(bytes) = corrupt_before {
                assert_eq!(std::fs::read(&path).expect("read corrupt fixture"), bytes);
            }
            if let Some(before) = fixture_before {
                assert_eq!(
                    store::fixture_snapshot_for_test(&path).expect("snapshot fixture after run"),
                    before
                );
            }
            drop(held_writer);
            (json, exit_code, status)
        }

        #[test]
        fn all_store_modes_preserve_byte_identical_json_and_exit_semantics() {
            let (disabled_json, disabled_exit, disabled_status) = run_mode(StoreMode::Disabled);
            assert_eq!(disabled_status, StoreStatus::Disabled);

            let cases = [
                (StoreMode::Enabled, StoreStatus::Ready),
                (
                    StoreMode::Corrupt,
                    StoreStatus::RebuildNeeded(store::StoreRebuildReason::Corrupt),
                ),
                (
                    StoreMode::Future,
                    StoreStatus::Skipped(store::StoreSkipReason::FutureSchema {
                        found: store::CURRENT_SCHEMA_VERSION_FOR_TEST + 1,
                        supported: store::CURRENT_SCHEMA_VERSION_FOR_TEST,
                    }),
                ),
                (
                    StoreMode::Invalid,
                    StoreStatus::RebuildNeeded(store::StoreRebuildReason::InvalidSchema),
                ),
                (StoreMode::Busy, StoreStatus::BusySkipped),
            ];

            for (mode, expected_status) in cases {
                let (json, exit_code, status) = run_mode(mode);
                assert_eq!(status, expected_status);
                assert_eq!(json.as_bytes(), disabled_json.as_bytes());
                assert_eq!(exit_code, disabled_exit);
            }
        }
    }

    #[test]
    fn kernel_run_report_records_input_snapshot_and_provider_outputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("main.go"), "package main\n").expect("write go");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::write(
            temp.path().join("src/app.ts"),
            "export const answer = 42;\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        let snapshot = AnalysisKernel::input_snapshot_json_for_test(&output);
        let provider_outputs = AnalysisKernel::provider_output_report_for_test(&output);

        assert_eq!(snapshot["schema_version"], INPUT_SNAPSHOT_SCHEMA_VERSION);
        assert_eq!(
            provider_outputs
                .iter()
                .map(|row| row.provider_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "polint.source",
                "polint.go.syntax",
                "polint.ts.syntax",
                "polint.module_graph",
                "polint.symbol_graph",
                "polint.module_topology",
                "polint.semantic_mir",
                "polint.go.semantic",
                "polint.cfg",
                "polint.calls",
                "polint.ts.types",
                "polint.identity",
                "polint.abstract_domains",
                "polint.direct_summaries",
                "polint.entrypoints",
                "polint.reachability",
                "polint.extensions",
                "polint.type_value_alias",
                "polint.semantic_graph",
                "polint.solver",
                "polint.refined_calls",
                "polint.data_flow",
                "polint.evidence",
                "polint.metrics",
            ]
        );
    }

    #[test]
    fn direct_summaries_provider_output_reflects_final_summary_metadata() {
        let temp = tempfile::tempdir().expect("tempdir");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel run should succeed");
        let manifest = AnalysisKernel::provider_manifest("polint.direct_summaries");
        let generic = incremental::provider_output_digest_from_manifest(
            manifest,
            &provider_output_summary_parts(&output.db, manifest),
        );
        let direct_summaries = provider_output(&output, "polint.direct_summaries");

        assert_ne!(
            direct_summaries.output_digest, generic,
            "post-SCC direct summaries must use the direct-summaries digest, including provider parameters and dependency digests"
        );
        assert_eq!(
            direct_summaries.output_digest.kind,
            incremental::DigestKind::ProviderOutput
        );
    }

    #[test]
    fn failed_derived_provider_output_is_not_reported_as_trusted_fallback_digest() {
        let row = AnalysisKernel::provider_output_for_with_optional_digest(
            "polint.data_flow",
            &AnalysisDb::default(),
            incremental::CacheStats::default(),
            None,
            false,
        );

        assert_eq!(row.validation, "provider_failed");
        assert_eq!(
            row.output_digest.kind,
            incremental::DigestKind::ProviderOutput
        );
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn kernel_run_report_syntax_provider_rows_carry_adapter_cache_stats() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("main.go"), "package main\n").expect("write go");
        std::fs::write(temp.path().join("app.ts"), "export const app = 1;\n").expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");
        let go = provider_output(&output, "polint.go.syntax");
        let ts = provider_output(&output, "polint.ts.syntax");

        assert!(go.cache_stats.bypasses_disabled > 0);
        assert!(go.cache_stats.recomputes > 0);
        assert!(ts.cache_stats.bypasses_disabled > 0);
        assert!(ts.cache_stats.recomputes > 0);
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn kernel_run_report_module_graph_row_carries_layer_cache_stats() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::write(
            temp.path().join("src/app.ts"),
            "import tokens from './tokens';\n",
        )
        .expect("write app");
        std::fs::write(
            temp.path().join("src/tokens.ts"),
            "export const tokens = {};\n",
        )
        .expect("write tokens");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new(temp.path().join("cache").join("analysis"), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&["resolved_imports"]);

        let first = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("first kernel run should succeed");
        let second = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("second kernel run should succeed");

        let first_module_graph = provider_output(&first, "polint.module_graph");
        let second_module_graph = provider_output(&second, "polint.module_graph");

        assert_eq!(first_module_graph.cache_stats.misses, 1);
        assert_eq!(first_module_graph.cache_stats.recomputes, 1);
        assert_eq!(first_module_graph.cache_stats.writes, 1);
        assert_eq!(second_module_graph.cache_stats.hits, 1);
        assert_eq!(second_module_graph.cache_stats.verified_reuse, 1);
        assert_eq!(second_module_graph.cache_stats.recomputes, 0);
        assert_eq!(
            first_module_graph.output_digest,
            second_module_graph.output_digest
        );
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn kernel_run_report_symbol_graph_row_carries_layer_cache_stats() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::write(
            temp.path().join("src/app.ts"),
            "export function answer() { return 42; }\nexport const value = answer();\n",
        )
        .expect("write app");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new(temp.path().join("cache").join("analysis"), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&["symbols", "references"]);

        let first = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("first kernel run should succeed");
        let second = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("second kernel run should succeed");

        let first_symbol_graph = provider_output(&first, "polint.symbol_graph");
        let second_symbol_graph = provider_output(&second, "polint.symbol_graph");

        assert_eq!(first_symbol_graph.cache_stats.misses, 1);
        assert_eq!(first_symbol_graph.cache_stats.recomputes, 1);
        assert_eq!(first_symbol_graph.cache_stats.writes, 1);
        assert_eq!(second_symbol_graph.cache_stats.hits, 1);
        assert_eq!(second_symbol_graph.cache_stats.verified_reuse, 1);
        assert_eq!(second_symbol_graph.cache_stats.recomputes, 0);
        assert_eq!(
            first_symbol_graph.output_digest,
            second_symbol_graph.output_digest
        );
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn kernel_run_report_module_topology_row_carries_layer_cache_stats() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("package.json"),
            r#"{"name":"root","dependencies":{"react":"^18.0.0"}}"#,
        )
        .expect("write package");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::write(
            temp.path().join("src/app.ts"),
            "import React from 'react';\nexport function App() { return React.createElement('main'); }\n",
        )
        .expect("write app");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new(temp.path().join("cache").join("analysis"), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);

        let first = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("first kernel run should succeed");
        let second = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("second kernel run should succeed");
        let disabled_cache = Cache::new("", false);
        let disabled = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &disabled_cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("disabled-cache kernel run should succeed");

        let first_module_topology = provider_output(&first, "polint.module_topology");
        let second_module_topology = provider_output(&second, "polint.module_topology");
        let disabled_module_topology = provider_output(&disabled, "polint.module_topology");

        assert_eq!(first_module_topology.cache_stats.misses, 1);
        assert_eq!(first_module_topology.cache_stats.recomputes, 1);
        assert_eq!(first_module_topology.cache_stats.writes, 1);
        assert!(!first_module_topology.output_digest.value.is_empty());
        assert_eq!(second_module_topology.cache_stats.hits, 1);
        assert_eq!(second_module_topology.cache_stats.verified_reuse, 1);
        assert_eq!(second_module_topology.cache_stats.recomputes, 0);
        assert_eq!(
            first_module_topology.output_digest,
            second_module_topology.output_digest
        );
        assert_eq!(disabled_module_topology.cache_stats.bypasses_disabled, 1);
        assert_eq!(disabled_module_topology.cache_stats.recomputes, 1);
        assert!(!disabled_module_topology.output_digest.value.is_empty());
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn kernel_run_report_semantic_mir_row_carries_output_digest() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\nfunc answer() int { return 42 }\n",
        )
        .expect("write go");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function app() { return 42; }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");
        let semantic_mir = provider_output(&output, "polint.semantic_mir");

        assert_eq!(semantic_mir.schema_version, "semantic-mir-facts-1:1");
        assert!(!semantic_mir.output_digest.value.is_empty());
        assert_eq!(semantic_mir.cache_stats.recomputes, 1);
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn kernel_run_report_cfg_row_carries_output_digest() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function app() { return 42; }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");
        let cfg = provider_output(&output, "polint.cfg");

        assert_eq!(cfg.schema_version, "cfg-facts-1:1");
        assert!(!cfg.output_digest.value.is_empty());
        assert_eq!(cfg.cache_stats.recomputes, 1);
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn kernel_run_report_calls_row_carries_output_digest() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function app() { return 42; }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["control_flow"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");
        let calls = provider_output(&output, "polint.calls");

        assert_eq!(calls.schema_version, "calls-facts-1:1");
        assert!(!calls.output_digest.value.is_empty());
        assert_eq!(calls.cache_stats.recomputes, 1);
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn kernel_run_report_metrics_row_carries_layer_cache_stats() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::write(
            temp.path().join("src/app.ts"),
            "export function answer() { return 42; }\n",
        )
        .expect("write app");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new(temp.path().join("cache").join("analysis"), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&[
            "file_metrics",
            "function_metrics",
            "complexity_metrics",
        ]);

        let first = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("first kernel run should succeed");
        let second = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("second kernel run should succeed");

        let first_metrics = provider_output(&first, "polint.metrics");
        let second_metrics = provider_output(&second, "polint.metrics");

        assert_eq!(first_metrics.cache_stats.misses, 1);
        assert_eq!(first_metrics.cache_stats.recomputes, 1);
        assert_eq!(first_metrics.cache_stats.writes, 1);
        assert_eq!(second_metrics.cache_stats.hits, 1);
        assert_eq!(second_metrics.cache_stats.verified_reuse, 1);
        assert_eq!(second_metrics.cache_stats.recomputes, 0);
        assert_eq!(first_metrics.output_digest, second_metrics.output_digest);
    }

    #[test]
    fn kernel_surfaces_metrics_layer_cache_write_diagnostics() {
        let temp = tempfile::tempdir().expect("tempdir");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache_root = temp.path().join("cache");
        std::fs::create_dir_all(&cache_root).expect("cache root");
        std::fs::write(cache_root.join("layers"), "not a directory").expect("layer root file");
        let cache = Cache::new(cache_root.join("analysis"), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&["file_metrics"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");
        let metrics = provider_output(&output, "polint.metrics");

        assert_eq!(metrics.cache_stats.misses, 0);
        assert_eq!(metrics.cache_stats.invalid_evicted_reads, 1);
        assert_eq!(metrics.cache_stats.recomputes, 1);
        assert_eq!(metrics.cache_stats.writes, 0);
        assert!(output.diagnostics.iter().any(|diagnostic| {
            diagnostic.rule_id == "internal/cache"
                && diagnostic.file == "metrics layer"
                && diagnostic.message.contains("cache write failed")
        }));
    }

    #[test]
    fn kernel_run_report_source_and_derived_provider_rows_have_expected_stats_and_output_digests() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("app.ts"), "export const app = 1;\n").expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        for provider_id in [
            "polint.source",
            "polint.module_graph",
            "polint.symbol_graph",
            "polint.module_topology",
            "polint.metrics",
        ] {
            let row = provider_output(&output, provider_id);
            assert_eq!(row.cache_stats, CacheStats::default());
            assert!(!row.output_digest.value.is_empty());
        }

        // With an empty plan no rule requests a graph capability, so the
        // interprocedural/semantic pipeline (semantic_mir and everything
        // downstream) is gated off and never recomputes. Its provider row is still
        // emitted with a deterministic synthesized output digest.
        let semantic_mir = provider_output(&output, "polint.semantic_mir");
        assert_eq!(semantic_mir.cache_stats.recomputes, 0);
        assert!(!semantic_mir.output_digest.value.is_empty());
    }

    #[test]
    fn events_only_plan_stays_off_semantic_pipeline() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function app() { fetch('/health'); }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["events"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        assert_eq!(
            provider_output(&output, "polint.semantic_mir")
                .cache_stats
                .recomputes,
            0
        );
        assert_eq!(
            provider_output(&output, "polint.calls")
                .cache_stats
                .recomputes,
            0
        );
        assert_eq!(
            provider_output(&output, "polint.refined_calls")
                .cache_stats
                .recomputes,
            0
        );
        assert_eq!(
            provider_output(&output, "polint.data_flow")
                .cache_stats
                .recomputes,
            0
        );
        assert_eq!(
            provider_output(&output, "polint.evidence")
                .cache_stats
                .recomputes,
            0
        );
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn symbols_and_references_stay_off_semantic_pipeline() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function app() { return 42; }\nexport const value = app();\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["symbols", "references"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        assert_eq!(
            provider_output(&output, "polint.symbol_graph")
                .cache_stats
                .recomputes,
            1
        );
        for provider_id in [
            "polint.module_topology",
            "polint.semantic_mir",
            "polint.cfg",
            "polint.calls",
            "polint.refined_calls",
            "polint.data_flow",
            "polint.evidence",
        ] {
            assert_eq!(
                provider_output(&output, provider_id).cache_stats.recomputes,
                0,
                "{provider_id} should stay off for symbols/references-only plans"
            );
        }
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn control_flow_plan_keeps_cfg_and_refined_call_facts() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "function authorize() {}\nfunction dangerous() {}\nexport function app(input: boolean) { if (input) { authorize(); } dangerous(); }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["control_flow"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        for provider_id in [
            "polint.semantic_mir",
            "polint.go.semantic",
            "polint.cfg",
            "polint.calls",
            "polint.ts.types",
            "polint.identity",
            "polint.abstract_domains",
            "polint.direct_summaries",
            "polint.entrypoints",
            "polint.reachability",
            "polint.extensions",
            "polint.type_value_alias",
            "polint.semantic_graph",
            "polint.solver",
            "polint.refined_calls",
        ] {
            assert_eq!(
                provider_output(&output, provider_id).cache_stats.recomputes,
                1,
                "{provider_id} should run for control-flow plans"
            );
        }
        assert!(
            !output.db.call_sites().is_empty(),
            "control-flow plans should derive call-site facts"
        );
        assert!(
            !output.db.refined_call_edges().is_empty(),
            "control-flow plans should keep refined call edges for semantic target matching"
        );
        assert!(
            !output.db.cfg_nodes().is_empty(),
            "control-flow plans should derive CFG nodes for control ordering"
        );
        assert!(
            !output.db.cfg_reachability().is_empty(),
            "control-flow plans should derive CFG reachability rows"
        );
        assert!(
            !output.db.cfg_dominators().is_empty(),
            "control-flow plans should derive CFG dominator rows"
        );
        assert!(
            !output.db.cfg_postdominators().is_empty(),
            "control-flow plans should derive CFG postdominator rows"
        );
        for provider_id in ["polint.data_flow", "polint.evidence"] {
            assert_eq!(
                provider_output(&output, provider_id).cache_stats.recomputes,
                0,
                "{provider_id} should stay off unless a dataflow rule asks for it"
            );
        }
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn cfg_relations_are_derived_only_for_plans_that_read_them() {
        // The CFG and its reachability, dominance and control dependence rows
        // are read by the control-flow queries and the data-flow evidence, never
        // by call resolution: a TypeScript calls plan lowers no CFG at all.
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function app(input: string) { if (input) { dangerous(); } cleanup(); }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let run = |capability: &str| {
            let plan = AnalysisPlan::from_capability_names_for_test(&[capability]);
            AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("kernel should run")
        };

        let calls = run("calls");
        assert_eq!(
            provider_output(&calls, "polint.cfg").cache_stats.recomputes,
            1
        );
        assert!(
            calls.db.cfg_functions().is_empty(),
            "a TypeScript calls plan skips CFG lowering when no rule reads control or data flow"
        );
        assert!(calls.db.cfg_reachability().is_empty());
        assert!(calls.db.cfg_dominators().is_empty());
        assert!(calls.db.cfg_postdominators().is_empty());
        assert!(calls.db.cfg_control_dependence().is_empty());

        let control_flow = run("control_flow");
        assert!(!control_flow.db.cfg_functions().is_empty());
        assert!(!control_flow.db.cfg_reachability().is_empty());
        assert!(!control_flow.db.cfg_postdominators().is_empty());
    }

    /// Skipping CFG lowering for a plan that reads no control or data flow
    /// changes no call fact: sites, targets and refined edges, with their tier
    /// and status, equal those of a plan that lowers the CFG.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn a_calls_plan_without_cfg_lowering_resolves_calls_as_a_control_flow_plan_does() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("lib.ts"),
            "export function helper(x: string) { return x; }\nexport class Box { open(v: string) { return helper(v); } }\n",
        )
        .expect("write lib.ts");
        std::fs::write(
            temp.path().join("app.ts"),
            "import { helper, Box } from './lib';\nexport function run(input: string) {\n  const fnRef = helper;\n  const box = new Box();\n  if (input) { return fnRef(input); }\n  try { box.open(input); } finally { helper('done'); }\n  return [input].map(helper);\n}\n",
        )
        .expect("write app.ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let run = |capabilities: &[&str]| {
            let plan = AnalysisPlan::from_capability_names_for_test(capabilities);
            AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("kernel should run")
        };
        let call_facts = |output: &KernelOutput| {
            let key = |id| output.db.resolve_stable_key(id).to_string();
            let mut rows = Vec::new();
            for site in output.db.call_sites() {
                rows.push(format!(
                    "site {} {:?} {:?}",
                    key(site.stable_key),
                    site.callee,
                    site.status
                ));
            }
            for target in output.db.call_targets() {
                rows.push(format!(
                    "target {} {:?} {:?} {:?}",
                    key(target.stable_key),
                    target.target_function,
                    target.synthetic_target,
                    target.algorithm
                ));
            }
            for edge in output.db.refined_call_edges() {
                rows.push(format!(
                    "edge {} {:?} {:?} {:?}",
                    key(edge.stable_key),
                    edge.tier,
                    edge.status,
                    edge.target_function
                ));
            }
            rows
        };

        let calls_only = run(&["call_graph"]);
        let with_control_flow = run(&["call_graph", "control_flow"]);
        assert!(
            calls_only.db.cfg_functions().is_empty(),
            "no CFG was lowered"
        );
        assert!(!with_control_flow.db.cfg_functions().is_empty());
        let facts = call_facts(&calls_only);
        assert!(facts.iter().any(|row| row.starts_with("edge ")));
        assert_eq!(facts, call_facts(&with_control_flow));
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn evidence_provider_is_demand_only_and_skipped_for_dataflow() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function source() { return 'secret'; }\nexport function sink(v: string) { return v; }\nexport function run() { return sink(source()); }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);

        let dataflow_plan = AnalysisPlan::from_capability_names_for_test(&["dataflow"]);
        let dataflow = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &dataflow_plan,
            parallel: false,
        })
        .expect("dataflow kernel run");
        assert_eq!(
            provider_output(&dataflow, "polint.data_flow")
                .cache_stats
                .recomputes,
            1
        );
        assert_eq!(
            provider_output(&dataflow, "polint.evidence")
                .cache_stats
                .recomputes,
            0
        );
        assert!(dataflow.db.evidence_nodes().is_empty());

        let evidence_plan = AnalysisPlan::from_capability_names_for_test(&["evidence"]);
        let evidence = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &evidence_plan,
            parallel: false,
        })
        .expect("evidence kernel run");
        assert_eq!(
            provider_output(&evidence, "polint.data_flow")
                .cache_stats
                .recomputes,
            1
        );
        assert_eq!(
            provider_output(&evidence, "polint.evidence")
                .cache_stats
                .recomputes,
            1
        );
        assert!(!evidence.db.evidence_nodes().is_empty());
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn deep_rule_check_fast_path_matches_eager_facts_for_calls_and_dataflow() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function helper(x: string) { return x; }\nexport function run(input: string) { const fnRef = helper; if (input) { return fnRef(input); } return helper('fallback'); }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);

        for capabilities in [
            &["call_graph"][..],
            &["control_flow"][..],
            &["dataflow"][..],
        ] {
            let plan = AnalysisPlan::from_capability_names_for_test(capabilities);
            let eager = AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("eager run");
            let fast =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &cache,
                    config_digest: "config",
                    rule_digest: "rules",
                    plan: &plan,
                    parallel: false,
                })
                .expect("fast-path run");

            assert_eq!(
                fast.db.call_sites().len(),
                eager.db.call_sites().len(),
                "call_sites mismatch for {capabilities:?}"
            );
            assert_eq!(
                fast.db.call_targets().len(),
                eager.db.call_targets().len(),
                "call_targets mismatch for {capabilities:?}"
            );
            let refined_keys = |output: &KernelOutput| -> Vec<(String, String)> {
                output
                    .db
                    .refined_call_edges()
                    .iter()
                    .map(|edge| {
                        (
                            output.db.resolve_stable_key(edge.stable_key).to_string(),
                            format!("{:?}:{:?}", edge.tier, edge.status),
                        )
                    })
                    .collect()
            };
            assert_eq!(
                refined_keys(&fast),
                refined_keys(&eager),
                "refined_call_edges mismatch for {capabilities:?}"
            );
            let df_node_keys = |output: &KernelOutput| -> Vec<String> {
                output
                    .db
                    .data_flow_nodes()
                    .iter()
                    .map(|node| output.db.resolve_stable_key(node.stable_key).to_string())
                    .collect()
            };
            assert_eq!(
                df_node_keys(&fast),
                df_node_keys(&eager),
                "data_flow_nodes mismatch for {capabilities:?}"
            );
            let df_edge_keys = |output: &KernelOutput| -> Vec<String> {
                output
                    .db
                    .data_flow_edges()
                    .iter()
                    .map(|edge| output.db.resolve_stable_key(edge.stable_key).to_string())
                    .collect()
            };
            assert_eq!(
                df_edge_keys(&fast),
                df_edge_keys(&eager),
                "data_flow_edges mismatch for {capabilities:?}"
            );
        }
    }

    /// The fast path is taken only by a rule check that nothing else reads deep
    /// metadata for: not with validation, not with the semantic store, and not
    /// with a local extension, whose facts are deduplicated against native
    /// metadata rows.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn the_fast_path_is_off_whenever_validation_the_store_or_an_extension_reads_metadata() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function helper(x: string) { return x; }\nexport function run() { return helper('a'); }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let plan = AnalysisPlan::from_capability_names_for_test(&["call_graph"]);
        let fast_path_taken = |cache: &Cache| {
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("rule-check run")
            .db
            .skip_in_memory_digests()
        };
        assert!(fast_path_taken(&Cache::new("", false)));
        assert!(
            !fast_path_taken(
                &Cache::default_for_repo(temp.path(), true).with_semantic_store_enabled_for_test()
            ),
            "the semantic store reads provider digests"
        );

        // A local extension the repository declares, as the input snapshot
        // records it.
        let extension = temp.path().join(".polint/extensions/demo");
        std::fs::create_dir_all(extension.join("src")).expect("create extension");
        std::fs::write(
            extension.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write extension manifest");
        std::fs::write(extension.join("src/main.rs"), "fn main() {}\n").expect("write extension");
        let loaded = load_config(temp.path()).expect("config loads");
        let (db, _) = crate::fs::load_analysis_files_scoped(&loaded, None).expect("load files");
        let snapshot = incremental::input_snapshot_from_run_inputs(
            &loaded,
            &db,
            "config",
            "rules",
            plan.digest(),
            AnalysisKernel::provider_manifests(),
        );
        assert!(
            snapshot
                .extensions
                .iter()
                .any(|component| component.status
                    != crate::analysis_api::InputComponentStatus::Absent),
            "the fixture declares a present extension"
        );
        assert!(!deep_rule_check_fast_path_applies(
            true,
            false,
            false,
            &snapshot.extensions
        ));
        assert!(deep_rule_check_fast_path_applies(true, false, false, &[]));
        assert!(
            !deep_rule_check_fast_path_applies(true, true, false, &[]),
            "validation"
        );
        assert!(
            !deep_rule_check_fast_path_applies(true, false, true, &[]),
            "semantic store"
        );
        assert!(
            !deep_rule_check_fast_path_applies(false, false, false, &[]),
            "not a rule check"
        );
    }

    /// Fails naming the fact families (each line's first word) that differ.
    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    fn assert_same_facts(actual: &[String], expected: &[String], label: &str) {
        let family = |line: &String| line.split(' ').next().unwrap_or_default().to_string();
        let differing = actual
            .iter()
            .chain(expected)
            .map(family)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter(|name| {
                let pick = |lines: &[String]| {
                    lines
                        .iter()
                        .filter(|line| &family(line) == name)
                        .cloned()
                        .collect::<Vec<_>>()
                };
                pick(actual) != pick(expected)
            })
            .collect::<Vec<_>>();
        let pick = |lines: &[String], name: &String| {
            lines
                .iter()
                .filter(|line| &family(line) == name)
                .cloned()
                .collect::<Vec<_>>()
        };
        let first_differences = differing
            .iter()
            .map(|name| {
                let (left, right) = (pick(actual, name), pick(expected, name));
                let line = |lines: &[String]| lines.join("\n");
                let (left, right) = (line(&left), line(&right));
                let at = left
                    .bytes()
                    .zip(right.bytes())
                    .position(|(a, b)| a != b)
                    .unwrap_or(left.len().min(right.len()));
                let window = |text: &str| {
                    let start = text.floor_char_boundary(at.saturating_sub(120));
                    let end = text.ceil_char_boundary((at + 240).min(text.len()));
                    text[start..end].to_string()
                };
                format!(
                    "{name}:\n  actual   …{}\n  expected …{}",
                    window(&left),
                    window(&right)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            differing.is_empty(),
            "{label}: facts differ in {differing:?}\n{first_differences}"
        );
    }

    /// Release rule checks skip deep metadata hashing and provider output
    /// digests. Across a cold run, a warm run from the layer cache and a run
    /// after an edit, Go and TypeScript facts from that path must equal an
    /// eager run with no cache, fact for fact.
    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn deep_rule_check_fast_path_matches_eager_facts_cold_warm_and_after_an_edit() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create repo");
        std::fs::write(
            repo.join("app.ts"),
            "import { helper } from './lib';\nexport function run(input: string) { const fnRef = helper; if (input) { return fnRef(input); } return helper('fallback'); }\n",
        )
        .expect("write app.ts");
        std::fs::write(
            repo.join("lib.ts"),
            "export function helper(x: string) { return x; }\nexport function other() { return helper('o'); }\n",
        )
        .expect("write lib.ts");
        std::fs::write(repo.join("go.mod"), "module example.com/m\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            repo.join("main.go"),
            "package main\n\nfunc helper(x int) int { return x }\n\nfunc main() {\n\tf := helper\n\t_ = f(1)\n\t_ = helper(2)\n}\n",
        )
        .expect("write main.go");
        let plan = AnalysisPlan::from_capability_names_for_test(&[
            "call_graph",
            "control_flow",
            "dataflow",
            "symbols",
            "references",
            "module_graph",
            "file_metrics",
            "function_metrics",
            "complexity_metrics",
        ]);
        let cached = Cache::new(temp.path().join("cache"), true);
        let uncached = Cache::new("", false);

        let facts = |output: &KernelOutput| -> Vec<String> {
            let db = &output.db;
            let key = |stable_key| db.resolve_stable_key(stable_key).to_string();
            let mut out = Vec::new();
            out.extend(db.call_sites().iter().map(|site| format!("site {site:?}")));
            out.extend(
                db.call_targets()
                    .iter()
                    .map(|target| format!("target {target:?}")),
            );
            out.extend(db.refined_call_edges().iter().map(|edge| {
                format!(
                    "refined {} {:?} {:?}",
                    key(edge.stable_key),
                    edge.tier,
                    edge.status
                )
            }));
            out.extend(
                db.data_flow_nodes()
                    .iter()
                    .map(|node| format!("df-node {}", key(node.stable_key))),
            );
            out.extend(
                db.data_flow_edges()
                    .iter()
                    .map(|edge| format!("df-edge {}", key(edge.stable_key))),
            );
            // Every other family a rule can reach, whole: the fast path may skip
            // metadata and digests, never facts.
            macro_rules! whole {
                ($($family:ident),* $(,)?) => {
                    $(out.push(format!(concat!(stringify!($family), " {:?}"), db.$family()));)*
                };
            }
            // Files by identity: their `Debug` includes caches filled lazily.
            out.extend(db.files().iter().map(|file| {
                format!(
                    "files {} {:?} {}",
                    file.relative_path, file.language, file.content_hash
                )
            }));
            // Symbol-graph rows in order: a graph restored from the layer cache
            // lists them as a fresh one does.
            whole!(
                symbols,
                definitions,
                references,
                packages,
                functions,
                go_types,
                imports,
                resolved_imports,
                module_nodes,
                module_edges,
                branches,
                tests,
                file_metrics,
                function_metrics,
                complexity_metrics,
                ts_components,
                ts_classes,
                string_literals,
                jsx_attributes,
                unresolved_calls,
                data_flow_models,
                abstract_domain_observations,
                abstract_domain_events,
                summary_facts,
                summary_events,
                entrypoint_facts,
                reachability_roots,
                go_semantic_functions,
                go_semantic_callsites,
                go_semantic_method_sets,
                go_semantic_routes,
                type_facts,
                value_facts,
                scopes,
                exports,
                cfg_functions,
                cfg_nodes,
                cfg_blocks,
                cfg_edges,
                cfg_reachability,
                cfg_dominators,
                cfg_postdominators,
                cfg_control_dependence,
            );
            out
        };
        let check = |label: &str| {
            let loaded = load_config(&repo).expect("default config loads");
            let input = |cache| KernelInput {
                loaded: &loaded,
                cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            };
            let eager =
                AnalysisKernel::run_for_rule_check_with_validation_for_test(input(&uncached))
                    .expect("eager run");
            let fast =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(input(&cached))
                    .expect("fast-path run");
            let eager_facts = facts(&eager);
            assert!(
                eager_facts.iter().any(|fact| fact.starts_with("target ")),
                "{label}: the fixture produces call targets"
            );
            // TypeScript type facts are not emitted for rule checks: no SDK
            // view or policy query reads them, and Go refinement reads only
            // Go places. Every other family must match.
            let rule_visible = |lines: Vec<String>| {
                lines
                    .into_iter()
                    .filter(|line| !line.starts_with("type_facts "))
                    .collect::<Vec<_>>()
            };
            // With the layer cache off, providers take their uncached branches,
            // which skip their digests on the fast path too.
            let fast_uncached =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(input(&uncached))
                    .expect("fast-path run without a cache");
            assert_same_facts(
                &rule_visible(facts(&fast_uncached)),
                &rule_visible(eager_facts.clone()),
                &format!("{label} without a cache"),
            );
            assert_same_facts(
                &rule_visible(facts(&fast)),
                &rule_visible(eager_facts),
                label,
            );
            // What a rule check reports besides facts: its diagnostics,
            // capability support and completeness, and the rules it blocks.
            let reported = |output: &KernelOutput| {
                (
                    format!("{:?}", output.diagnostics),
                    output.capability_support.clone(),
                    output.completeness.clone(),
                    output.runtime_blocked_rules.clone(),
                    output.db.unavailable_capabilities().clone(),
                )
            };
            assert_eq!(reported(&fast), reported(&eager), "{label}: reported");
            assert_eq!(
                reported(&fast_uncached),
                reported(&eager),
                "{label} without a cache: reported"
            );
        };

        check("cold");
        check("warm");
        // An eager run (as `polint facts` or `unknowns` makes) reading the layer
        // and call caches the fast path wrote answers as an uncached one.
        {
            let loaded = load_config(&repo).expect("default config loads");
            let input = |cache| KernelInput {
                loaded: &loaded,
                cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            };
            let from_fast_cache = AnalysisKernel::run(input(&cached)).expect("eager cached run");
            let uncached_eager = AnalysisKernel::run(input(&uncached)).expect("eager run");
            assert_same_facts(
                &facts(&from_fast_cache),
                &facts(&uncached_eager),
                "an eager run over the fast path's cache",
            );
        }
        std::fs::write(
            repo.join("lib.ts"),
            "export function helper(x: string) { return x; }\nexport function other() { return helper('o') + helper('p'); }\nexport function third() { return other(); }\n",
        )
        .expect("edit lib.ts");
        std::fs::write(
            repo.join("main.go"),
            "package main\n\nfunc helper(x int) int { return x }\n\nfunc twice(x int) int { return helper(helper(x)) }\n\nfunc main() {\n\tf := twice\n\t_ = f(1)\n}\n",
        )
        .expect("edit main.go");
        check("edit");
        check("warm after edit");
    }

    #[test]
    #[ignore = "synthetic performance smoke; run manually with POLINT_SYNTHETIC_FILES=N"]
    fn control_flow_synthetic_refined_pipeline_benchmark() {
        let file_count = std::env::var("POLINT_SYNTHETIC_FILES")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(100);
        if file_count > 500 && std::env::var_os("POLINT_SYNTHETIC_ALLOW_LARGE").is_none() {
            panic!(
                "refusing to generate {file_count} files without POLINT_SYNTHETIC_ALLOW_LARGE=1"
            );
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).expect("create src");
        for index in 0..file_count {
            std::fs::write(
                src.join(format!("route_{index:05}.ts")),
                format!(
                    "\
export function route_{index}(input: string) {{
  authorize(input);
  fetch(`/api/${{input}}`);
  cleanup(input);
}}

function authorize(value: string) {{ return value.length > 0; }}
function cleanup(value: string) {{ return value.trim(); }}
"
                ),
            )
            .expect("write synthetic file");
        }

        let loaded = load_config(temp.path()).expect("default config loads");
        let cache_enabled = std::env::var_os("POLINT_SYNTHETIC_CACHE").is_some();
        let cache_root = std::env::var_os("POLINT_SYNTHETIC_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| temp.path().join(".polint-cache"));
        let cache = Cache::new(cache_root, cache_enabled);
        let plan = AnalysisPlan::from_capability_names_for_test(&["control_flow"]);

        let started = Instant::now();
        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: true,
        })
        .expect("kernel should run");
        let elapsed = started.elapsed();

        eprintln!(
            "control_flow refined synthetic: files={} functions={} mir_ops={} cfg_nodes={} call_sites={} refined_edges={} domain_obs={} summary_facts={} semantic_nodes={} semantic_edges={} semantic_constraints={} type_facts={} points_to_constraints={} points_to_sets={} solver_edges={} metadata_rows={} elapsed_ms={:.3}",
            output.db.files().len(),
            output.db.functions().len(),
            output.db.mir_operations().len(),
            output.db.cfg_nodes().len(),
            output.db.call_sites().len(),
            output.db.refined_call_edges().len(),
            output.db.abstract_domain_observations().len(),
            output.db.summary_facts().len(),
            output.db.semantic_nodes().len(),
            output.db.semantic_edges().len(),
            output.db.semantic_constraints().len(),
            output.db.type_facts().len(),
            output.db.points_to_constraints().len(),
            output.db.points_to_sets().len(),
            output.db.solver_derived_edges().len(),
            output.db.fact_meta().rows().count(),
            elapsed.as_secs_f64() * 1000.0
        );
        for provider_id in [
            "polint.module_graph",
            "polint.symbol_graph",
            "polint.semantic_mir",
            "polint.go.semantic",
            "polint.cfg",
            "polint.calls",
            "polint.ts.types",
            "polint.identity",
            "polint.abstract_domains",
            "polint.direct_summaries",
            "polint.entrypoints",
            "polint.reachability",
            "polint.extensions",
            "polint.type_value_alias",
            "polint.semantic_graph",
            "polint.solver",
            "polint.refined_calls",
        ] {
            let stats = &provider_output(&output, provider_id).cache_stats;
            if cache_enabled {
                assert!(
                    stats.recomputes == 1 || stats.hits + stats.verified_reuse > 0,
                    "{provider_id} should recompute or reuse cache for synthetic control-flow benchmark"
                );
            } else {
                assert_eq!(
                    stats.recomputes, 1,
                    "{provider_id} should run for synthetic control-flow benchmark"
                );
            }
        }
        for provider_id in ["polint.data_flow", "polint.evidence"] {
            assert_eq!(
                provider_output(&output, provider_id).cache_stats.recomputes,
                0,
                "{provider_id} should stay off for synthetic control-flow benchmark"
            );
        }
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn calls_plan_skips_data_flow_and_evidence() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function root() { target(); }\nexport function target() {}\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        assert_eq!(
            provider_output(&output, "polint.refined_calls")
                .cache_stats
                .recomputes,
            1
        );
        assert_eq!(
            provider_output(&output, "polint.data_flow")
                .cache_stats
                .recomputes,
            0
        );
        assert_eq!(
            provider_output(&output, "polint.evidence")
                .cache_stats
                .recomputes,
            0
        );
    }

    /// A value that flows down a chain of copies is solved once per node. The
    /// solver stores the calls it resolves, not every pair of nodes the chain
    /// connects, so a deep chain of conditionals costs its length and not its
    /// square.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn a_two_hundred_deep_conditional_chain_stores_solver_edges_linear_in_its_depth() {
        let depth = 200;
        let mut chain = String::from("f()");
        for level in 0..depth {
            chain = format!("v === {level} ? f() : {chain}");
        }
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("main.mjs"),
            format!("function f() {{}}\nexport function g(v) {{ const t = {chain}; return t; }}\n"),
        )
        .expect("write source");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);
        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        let calls = output.db.call_sites().len();
        assert!(calls > depth, "every call in the chain is a call site");
        let stored = output.db.solver_derived_edges().len();
        assert!(
            stored <= 2 * calls,
            "{stored} solver edges for {calls} call sites"
        );
        let resolved_to_f = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.target_function.is_some())
            .count();
        assert!(resolved_to_f > depth, "every call to f keeps its target");
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn ts_function_returns_flow_through_their_return_place_to_the_consuming_call() {
        use crate::analysis_neutral::calls::facts::ClaimTier;
        use crate::analysis_neutral::points_to::facts::PointsToPrecision;
        use crate::analysis_neutral::semantic_graph::constraints::ConstraintKind;
        use crate::analysis_neutral::semantic_graph::facts::NodeKind;

        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("app.ts"),
            "export function make() { const made = function () {}; return made; }\n\
             export function run() { const got = make(); got(); }\n",
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);
        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        let functions = output.db.functions();
        let function_named = |name: &str| {
            functions
                .iter()
                .find(|function| function.name == name)
                .unwrap_or_else(|| panic!("{name} is a function"))
        };
        let make = function_named("make");
        let run = function_named("run").id;
        let made = functions
            .iter()
            .find(|function| {
                function.id != make.id
                    && function.span.start_byte > make.span.start_byte
                    && function.span.end_byte < make.span.end_byte
            })
            .expect("the function expression in make is a function")
            .id;
        let make = make.id;
        let nodes = output.db.semantic_nodes();
        let ret = nodes
            .iter()
            .find(|node| node.kind == NodeKind::FunctionReturn(make))
            .expect("make has a return place")
            .id;
        assert!(
            nodes
                .iter()
                .any(|node| node.kind == NodeKind::FunctionThis(make)),
            "make has a this place"
        );
        // The value flow of the file describes every value make returns, so it
        // replaces the summary of make's returns.
        let returns = output
            .db
            .semantic_constraints()
            .iter()
            .filter(|constraint| {
                matches!(constraint.kind, ConstraintKind::CopyEdge { dst, .. } if dst == ret)
            })
            .collect::<Vec<_>>();
        assert!(
            !returns.is_empty(),
            "make's returns copy into its return place"
        );
        assert!(
            returns
                .iter()
                .all(|constraint| constraint.precision != PointsToPrecision::SummaryProjected),
            "the value flow replaces the summary of make's returns: {returns:?}"
        );
        // The returned function is the only value `got` holds, and the value
        // flow describes it completely: the call reaches it, and only it.
        let from_run = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.caller == run && edge.target_function != Some(make))
            .collect::<Vec<_>>();
        assert!(
            from_run
                .iter()
                .any(|edge| edge.target_function == Some(made)
                    && edge.precision.tier() == ClaimTier::Exact),
            "the returned function is the exact target of the consuming call: {from_run:?}"
        );
        assert!(
            from_run
                .iter()
                .all(|edge| edge.target_function == Some(made)),
            "the consuming call reaches nothing but the returned function: {from_run:?}"
        );
    }

    #[test]
    fn kernel_run_report_synthetic_manifest_consumption_helpers_are_removed_from_kernel() {
        let source = std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/analysis_kernel/mod.rs"),
        )
        .expect("read analysis kernel source");

        let forbidden_terms = [
            ["provider", "manifest", "metadata", "token"].join("_"),
            ["provider", "manifest", "metadata", "weight"].join("_"),
            ["provider", "kind", "weight"].join("_"),
            ["language", "scope", "weight"].join("_"),
            ["cache", "policy", "weight"].join("_"),
            ["precision", "ceiling", "weight"].join("_"),
            ["schema", "version", "weight"].join("_"),
            ["", "manifest", "metadata", "token"].join("_"),
        ];

        for forbidden in forbidden_terms {
            assert!(
                !source.contains(&forbidden),
                "synthetic manifest helper remains in kernel: {forbidden}"
            );
        }
    }

    #[test]
    fn framework_entrypoint_internals_do_not_leak_into_public_surfaces_no_leak() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let markers = framework_internal_markers();

        let summary = run_summary_naming_every_reportable_provider();
        let rendered = crate::diagnostics::render(
            crate::diagnostics::OutputFormat::Json,
            &[],
            crate::diagnostics::RenderOpts {
                json: crate::diagnostics::JsonReportMeta {
                    tool_name: "polint",
                    tool_version: "test",
                },
                color: crate::diagnostics::ColorChoice::Never,
                sources: None,
                rule_execution: &summary.rules,
                run_summary: &summary,
                include_timings: false,
            },
        );
        assert_no_framework_markers("polint check --format json", &rendered, &markers);

        let mut public_surfaces = Vec::new();
        collect_files_with_extensions(&crate_root.join("src/sdk"), &["rs"], &mut public_surfaces);
        public_surfaces.extend([
            crate_root.join("src/runner/mod.rs"),
            crate_root.join("src/cli/mod.rs"),
            crate_root.join("src/lib.rs"),
            repo_root.join("README.md"),
            repo_root.join("docs/API-VISIBILITY-PLAN.md"),
        ]);
        collect_files_with_extensions(&repo_root.join("docs/facts"), &["md"], &mut public_surfaces);
        public_surfaces.sort();
        public_surfaces.dedup();

        for source_path in public_surfaces {
            if !source_path.exists() {
                continue;
            }
            let source = std::fs::read_to_string(&source_path)
                .unwrap_or_else(|error| panic!("read {}: {error}", source_path.display()));
            assert_no_framework_markers(&source_path.display().to_string(), &source, &markers);
        }
    }

    #[test]
    fn refined_call_internals_do_not_leak_into_public_surfaces_no_leak() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let markers = refined_call_internal_markers();

        let summary = run_summary_naming_every_reportable_provider();
        let rendered = crate::diagnostics::render(
            crate::diagnostics::OutputFormat::Json,
            &[],
            crate::diagnostics::RenderOpts {
                json: crate::diagnostics::JsonReportMeta {
                    tool_name: "polint",
                    tool_version: "test",
                },
                color: crate::diagnostics::ColorChoice::Never,
                sources: None,
                rule_execution: &summary.rules,
                run_summary: &summary,
                include_timings: false,
            },
        );
        assert_no_refined_call_markers("polint check --format json", &rendered, &markers);

        let mut public_surfaces = Vec::new();
        collect_files_with_extensions(&crate_root.join("src/sdk"), &["rs"], &mut public_surfaces);
        public_surfaces.extend([
            crate_root.join("src/runner/mod.rs"),
            crate_root.join("src/cli/mod.rs"),
            crate_root.join("src/lib.rs"),
            repo_root.join("README.md"),
        ]);
        collect_files_with_extensions(&repo_root.join("docs/facts"), &["md"], &mut public_surfaces);
        public_surfaces.sort();
        public_surfaces.dedup();

        for source_path in public_surfaces {
            if !source_path.exists() {
                continue;
            }
            let source = std::fs::read_to_string(&source_path)
                .unwrap_or_else(|error| panic!("read {}: {error}", source_path.display()));
            assert_no_refined_call_markers(&source_path.display().to_string(), &source, &markers);
        }
    }

    #[test]
    fn data_flow_public_no_leak() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let markers = data_flow_internal_markers();

        let summary = run_summary_naming_every_reportable_provider();
        let rendered = crate::diagnostics::render(
            crate::diagnostics::OutputFormat::Json,
            &[],
            crate::diagnostics::RenderOpts {
                json: crate::diagnostics::JsonReportMeta {
                    tool_name: "polint",
                    tool_version: "test",
                },
                color: crate::diagnostics::ColorChoice::Never,
                sources: None,
                rule_execution: &summary.rules,
                run_summary: &summary,
                include_timings: false,
            },
        );
        assert_no_data_flow_markers("polint check --format json", &rendered, &markers);

        let mut public_surfaces = Vec::new();
        collect_files_with_extensions(&crate_root.join("src/sdk"), &["rs"], &mut public_surfaces);
        public_surfaces.extend([
            crate_root.join("src/runner/mod.rs"),
            crate_root.join("src/cli/mod.rs"),
            crate_root.join("src/lib.rs"),
            repo_root.join("README.md"),
        ]);
        collect_files_with_extensions(&repo_root.join("docs/facts"), &["md"], &mut public_surfaces);
        public_surfaces.sort();
        public_surfaces.dedup();

        for source_path in public_surfaces {
            if !source_path.exists() {
                continue;
            }
            let source = std::fs::read_to_string(&source_path)
                .unwrap_or_else(|error| panic!("read {}: {error}", source_path.display()));
            assert_no_data_flow_markers(&source_path.display().to_string(), &source, &markers);
        }
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn typescript_framework_entrypoints_from_real_source_include_handler_and_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join(".polint.toml"),
            r#"
[workspace]
include = ["*.ts"]
"#,
        )
        .expect("write config");
        std::fs::write(
            temp.path().join("app.ts"),
            r#"
import express from "express";

const app = express();

function getUsers(req, res) {
  res.json([]);
}

function setup() {
  app.get("/api/users/:id", getUsers);
}
"#,
        )
        .expect("write ts");
        let loaded = load_config(temp.path()).expect("config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        let entrypoint = output
            .db
            .entrypoint_facts()
            .iter()
            .find(|entrypoint| entrypoint.framework_id == "ts.express")
            .expect("express entrypoint");
        let function_name = output
            .db
            .functions()
            .iter()
            .find(|function| function.id == entrypoint.target_function)
            .map(|function| function.name.as_str());

        assert_eq!(function_name, Some("getUsers"));
        assert_eq!(
            entrypoint.trigger_metadata.path.as_deref(),
            Some("/api/users/:id")
        );
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn framework_entrypoint_eval_fixture_sources_include_go_and_ts_entrypoints() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let fixture_repo =
            repo_root.join("tests/eval-fixtures/framework-entrypoints/mixed-go-ts/repo");
        let loaded = load_config(&fixture_repo).expect("fixture config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should run");

        let frameworks = output
            .db
            .entrypoint_facts()
            .iter()
            .map(|entrypoint| entrypoint.framework_id.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        let files = output
            .db
            .files()
            .iter()
            .map(|file| (file.relative_path.as_str(), file.language))
            .collect::<Vec<_>>();
        let imports = output
            .db
            .imports()
            .iter()
            .map(|import| (import.path.as_str(), import.language))
            .collect::<Vec<_>>();
        let call_sites = output
            .db
            .call_sites()
            .iter()
            .map(|site| (&site.callee, site.language))
            .collect::<Vec<_>>();

        assert!(
            frameworks.contains("go.net_http"),
            "expected Go net/http entrypoints, got {frameworks:#?}"
        );
        assert!(
            frameworks.contains("ts.express"),
            "expected TS Express entrypoints, got frameworks={frameworks:#?} files={files:#?} imports={imports:#?} calls={call_sites:#?}"
        );
        assert!(
            frameworks.contains("ts.mcp_sdk"),
            "expected TS MCP SDK entrypoints, got {frameworks:#?}"
        );
    }

    fn framework_internal_markers() -> [&'static str; 26] {
        [
            "polint.entrypoints",
            "EntrypointFact",
            "TrustBoundaryFact",
            "FrameworkDispatchEdgeFact",
            "UnresolvedFrameworkFact",
            "EntrypointKind",
            "TrustBoundarySourceKind",
            "DispatchEdgeKind",
            "UnresolvedFrameworkReason",
            "EntrypointPrecision",
            "EntrypointProvenance",
            "EntrypointConfidence",
            "EntrypointStatus",
            "recognizers_go",
            "recognizers_ts",
            "trust_boundaries",
            "dispatch",
            "derive_entrypoints_with_cache_stats",
            "extract_entrypoints",
            "recognize_go_entrypoints",
            "recognize_ts_entrypoints",
            "entrypoints_debug",
            "metadata_debug_json_for_test",
            "EntrypointStore",
            "EntrypointOutput",
            "Entrypoints<'_>",
        ]
    }

    fn refined_call_internal_markers() -> [&'static str; 15] {
        [
            "polint.refined_calls",
            "RefinedCallEdgeFact",
            "RefinedCallTier",
            "RefinedCallReason",
            "RefinedCallGraph",
            "refined_call_edges",
            "direct_plus_framework",
            "points_to_assisted",
            "extension_model",
            "derive_refined_calls_with_cache_stats",
            "RefinedCallStore",
            "RefinedCallOutput",
            "refined_calls.edge",
            "TypeValueFunctionToken",
            "DirectPlusFramework",
        ]
    }

    fn data_flow_internal_markers() -> [&'static str; 7] {
        [
            "polint.data_flow",
            "DataFlowNodeFact",
            "DataFlowEdgeFact",
            "DataFlowModelFact",
            "DataFlowBudgetFact",
            "summary_projected",
            "query path search",
        ]
    }

    /// A run summary naming every provider a successful run may report.
    ///
    /// The leak gates render a report rather than reading source, so they only
    /// cover `summary.providers[]` if the summary actually carries rows. An
    /// empty one silently exempts the whole vocabulary from the check.
    fn run_summary_naming_every_reportable_provider() -> crate::diagnostics::RunSummary {
        crate::diagnostics::RunSummary {
            rules: vec![crate::diagnostics::RuleExecutionRow {
                rule_id: "local/example".to_string(),
                planned: true,
                capabilities_ok: true,
                files_in_scope: 0,
                diagnostics_emitted: 0,
                skipped_reason: None,
                outcome: crate::diagnostics::RULE_OUTCOME_ANALYZED.to_string(),
                blocking_providers: Vec::new(),
                observed_events: 0,
                elapsed_us: None,
            }],
            providers: outcome::PUBLICLY_NAMED_PROVIDERS
                .iter()
                .map(|provider_id| crate::diagnostics::ProviderOutcomeRow {
                    provider_id: (*provider_id).to_string(),
                    status: "succeeded".to_string(),
                    stage: None,
                    reason: None,
                    elapsed_ms: None,
                    blockers: Vec::new(),
                    cache: None,
                    counts: std::collections::BTreeMap::new(),
                })
                .collect(),
            budgets: Vec::new(),
        }
    }

    fn assert_no_refined_call_markers(label: &str, source: &str, markers: &[&str]) {
        for marker in markers {
            assert!(
                !source.contains(marker),
                "{label} leaked refined-call internal marker `{marker}`"
            );
        }
    }

    fn assert_no_framework_markers(label: &str, source: &str, markers: &[&str]) {
        for marker in markers {
            assert!(
                !source.contains(marker),
                "{label} leaked framework internal marker `{marker}`"
            );
        }
    }

    fn assert_no_data_flow_markers(label: &str, source: &str, markers: &[&str]) {
        for marker in markers {
            assert!(
                !source.contains(marker),
                "{label} leaked data-flow internal marker `{marker}`"
            );
        }
    }

    fn collect_files_with_extensions(root: &Path, extensions: &[&str], files: &mut Vec<PathBuf>) {
        if !root.exists() {
            return;
        }
        for entry in std::fs::read_dir(root)
            .unwrap_or_else(|error| panic!("read {}: {error}", root.display()))
        {
            let entry = entry.expect("read public surface entry");
            let path = entry.path();
            if entry
                .file_type()
                .expect("public surface file type")
                .is_dir()
            {
                collect_files_with_extensions(&path, extensions, files);
            } else if path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extensions.contains(&extension))
            {
                files.push(path);
            }
        }
    }

    #[test]
    fn run_propagates_file_loading_errors() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut loaded = load_config(temp.path()).expect("default config loads");
        loaded.config.workspace.include = vec!["[".to_string()];
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();

        let result = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        });
        let Err(error) = result else {
            panic!("kernel should propagate load_analysis_files errors");
        };

        assert!(
            error.to_string().contains("invalid glob"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn run_surfaces_oversized_source_as_capability_diagnostic() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("ok.go"), "package main\n").expect("write ok.go");
        let oversized = temp.path().join("huge.go");
        {
            let file = std::fs::File::create(&oversized).expect("create huge.go");
            file.set_len(crate::fs::SOURCE_FILE_MAX_BYTES + 1)
                .expect("set oversized length");
        }
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::new("", false);
        let plan = AnalysisPlan::empty();

        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("kernel should continue after skipping oversized sources");

        assert_eq!(
            output
                .db
                .files()
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["ok.go"]
        );
        let diagnostic = output
            .diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.rule_id == "polint/capability" && diagnostic.file == "huge.go"
            })
            .expect("kernel must surface the load-time capability diagnostic");
        assert!(
            diagnostic.evidence.iter().any(|evidence| {
                evidence.label == "reason"
                    && evidence.value == "file-exceeds-source-read-size-limit"
            }),
            "missing oversized-source evidence: {diagnostic:?}"
        );
    }

    #[test]
    fn provider_manifests_cover_existing_kernel_providers() {
        let ids = AnalysisKernel::provider_manifests()
            .iter()
            .map(|manifest| manifest.id)
            .collect::<Vec<_>>();

        assert_eq!(
            ids,
            [
                "polint.source",
                "polint.go.syntax",
                "polint.ts.syntax",
                "polint.module_graph",
                "polint.symbol_graph",
                "polint.module_topology",
                "polint.semantic_mir",
                "polint.go.semantic",
                "polint.cfg",
                "polint.calls",
                "polint.ts.types",
                "polint.identity",
                "polint.abstract_domains",
                "polint.direct_summaries",
                "polint.entrypoints",
                "polint.reachability",
                "polint.extensions",
                "polint.type_value_alias",
                "polint.semantic_graph",
                "polint.solver",
                "polint.refined_calls",
                "polint.data_flow",
                "polint.evidence",
                "polint.metrics",
            ]
        );
    }

    #[test]
    fn missing_fact_metadata_reports_no_gaps_when_all_current_families_have_metadata() {
        let db = db_with_one_fact_from_every_current_family();

        let report = AnalysisKernel::missing_fact_metadata_for_test(&db);

        assert!(report.is_empty(), "unexpected missing metadata: {report:?}");
    }

    #[test]
    fn missing_fact_metadata_reports_removed_rows_sorted_by_family_and_run_id() {
        let mut db = db_with_one_fact_from_every_current_family();
        db.remove_fact_metadata_for_test(FactRef::new(FactFamily::Reference, 0));
        db.remove_fact_metadata_for_test(FactRef::new(FactFamily::FileMetric, 0));

        let report = AnalysisKernel::missing_fact_metadata_for_test(&db);

        assert_eq!(
            report,
            vec![
                MissingFactMeta {
                    family: FactFamily::FileMetric,
                    run_id: 0,
                },
                MissingFactMeta {
                    family: FactFamily::Reference,
                    run_id: 0,
                },
            ]
        );
    }

    /// A calls run over unchanged Go sources restores the call facts the first
    /// run computed instead of running the deep providers again, and its queries
    /// read the same facts; an edit makes the next run compute again.
    #[cfg(feature = "lang-go")]
    #[test]
    fn a_calls_run_over_unchanged_go_sources_restores_its_call_facts() {
        let temp = tempfile::tempdir().expect("temp directory");
        std::fs::write(
            temp.path().join("go.mod"),
            "module example.com/cached\n\ngo 1.22\n",
        )
        .expect("write go.mod");
        let source = "package main\n\ntype speaker interface{ speak() string }\n\ntype dog struct{}\n\nfunc (dog) speak() string { return \"woof\" }\n\nfunc helper(value int) int { return value + 1 }\n\nfunc main() {\n\tvar s speaker = dog{}\n\t_ = s.speak()\n\tf := helper\n\t_ = f(helper(1))\n}\n";
        std::fs::write(temp.path().join("main.go"), source).expect("write Go source");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::default_for_repo(temp.path(), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);
        let run = || {
            AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("kernel should run")
        };
        // What a query can read, by stable-key text rather than run-local ids.
        let call_facts = |output: &KernelOutput| {
            let interner = output.db.stable_key_interner();
            let key = |id| interner.resolve(id).to_string();
            let mut rows = Vec::new();
            for site in output.db.call_sites() {
                rows.push(format!(
                    "site {} {:?} {:?}",
                    key(site.stable_key),
                    site.callee,
                    site.status
                ));
            }
            for target in output.db.call_targets() {
                rows.push(format!(
                    "target {} {:?} {:?} {:?}",
                    key(target.stable_key),
                    target.target_function,
                    target.synthetic_target,
                    target.algorithm
                ));
            }
            for edge in output.db.refined_call_edges() {
                rows.push(format!(
                    "edge {} {:?} {:?} {:?}",
                    key(edge.stable_key),
                    edge.tier,
                    edge.status,
                    edge.target_function
                ));
            }
            for root in output.db.reachability_roots() {
                rows.push(format!("root {} {:?}", key(root.stable_key), root.id));
            }
            rows
        };

        let computed = run();
        if !crate::go::semantic::process::typed_frontend_loaded_for_tests(&computed.db) {
            eprintln!("skipping: the typed Go frontend loaded no package here");
            return;
        }
        assert!(!computed.db.refined_call_edges().is_empty());
        assert!(
            computed.db.call_targets().iter().any(|target| {
                target.algorithm == crate::analysis_neutral::calls::facts::CallAlgorithm::GoVta
            }),
            "the typed call layer answered the interface call"
        );
        for provider in call_cache::CACHED_PROVIDERS {
            assert_eq!(
                provider_output(&computed, provider).cache_stats.hits,
                0,
                "{provider} computes on the first run"
            );
        }

        let restored = run();
        for provider in call_cache::CACHED_PROVIDERS {
            let row = provider_output(&restored, provider);
            assert_eq!(row.cache_stats.hits, 1, "{provider} is restored");
            assert_eq!(
                row.output_digest,
                provider_output(&computed, provider).output_digest,
                "{provider} reports the digest the computing run recorded"
            );
        }
        assert!(
            restored.db.mir_bodies().is_empty(),
            "nothing below the call facts ran"
        );
        assert_eq!(call_facts(&restored), call_facts(&computed));
        assert_eq!(
            restored.diagnostics, computed.diagnostics,
            "a restored run reports what the computing run reported"
        );

        std::fs::write(
            temp.path().join("main.go"),
            source.replace("value + 1", "value + 2"),
        )
        .expect("edit Go source");
        let edited = run();
        assert_eq!(
            provider_output(&edited, "polint.semantic_mir")
                .cache_stats
                .hits,
            0,
            "an edit computes again"
        );
        assert!(!edited.db.mir_bodies().is_empty());
    }

    /// A rule check's fast path stores call facts without their output digests.
    /// An eager run over the same cache (as `polint facts` makes) never restores
    /// that entry: it computes, and reports the digests an uncached eager run
    /// reports. A second fast-path run still restores the fast path's entry.
    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn an_eager_go_calls_run_never_restores_the_fast_paths_call_cache_entry() {
        let temp = tempfile::tempdir().expect("temp directory");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create repo");
        std::fs::write(
            repo.join("go.mod"),
            "module example.com/fastcache\n\ngo 1.22\n",
        )
        .expect("write go.mod");
        std::fs::write(
            repo.join("main.go"),
            "package main\n\ntype speaker interface{ speak() string }\n\ntype dog struct{}\n\nfunc (dog) speak() string { return \"woof\" }\n\nfunc helper(value int) int { return value + 1 }\n\nfunc main() {\n\tvar s speaker = dog{}\n\t_ = s.speak()\n\tf := helper\n\t_ = f(helper(1))\n}\n",
        )
        .expect("write Go source");
        let loaded = load_config(&repo).expect("default config loads");
        let cached = Cache::new(temp.path().join("cache"), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);
        let input = |cache| KernelInput {
            loaded: &loaded,
            cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        };
        let fast = || {
            AnalysisKernel::run_for_rule_check_without_validation_for_test(input(&cached))
                .expect("fast-path run")
        };

        let first_fast = fast();
        if !crate::go::semantic::process::typed_frontend_loaded_for_tests(&first_fast.db) {
            eprintln!("skipping: the typed Go frontend loaded no package here");
            return;
        }
        for provider in call_cache::CACHED_PROVIDERS {
            assert_eq!(
                provider_output(&first_fast, provider).cache_stats.hits,
                0,
                "{provider} computes on the first fast-path run"
            );
        }

        let eager_over_fast_cache = AnalysisKernel::run(input(&cached)).expect("eager cached run");
        // Digests name the cache a run used, so the comparison is an eager run
        // over a cache the fast path never wrote.
        let fresh = Cache::new(temp.path().join("fresh-cache"), true);
        let eager_fresh = AnalysisKernel::run(input(&fresh)).expect("eager fresh run");
        for provider in call_cache::CACHED_PROVIDERS {
            let row = provider_output(&eager_over_fast_cache, provider);
            assert_eq!(
                row.cache_stats.hits, 0,
                "{provider}: an eager run does not restore the fast path's entry"
            );
            assert_eq!(
                row.output_digest,
                provider_output(&eager_fresh, provider).output_digest,
                "{provider}: an eager run over the fast path's cache reports real digests"
            );
        }

        let second_fast = fast();
        for provider in call_cache::CACHED_PROVIDERS {
            assert_eq!(
                provider_output(&second_fast, provider).cache_stats.hits,
                1,
                "{provider}: the fast path restores its own entry"
            );
        }
    }

    /// A data-flow run over unchanged Go sources restores the call facts too,
    /// but still runs the semantic sidecar's provider for the flow programs an
    /// entry does not hold, and its questions get the computing run's answers.
    #[cfg(feature = "lang-go")]
    #[test]
    fn a_go_data_flow_run_over_unchanged_sources_restores_call_facts_and_reads_flow_programs() {
        use crate::sdk::dataflow::{FlowSink, FlowSource, FlowSpec};

        let temp = tempfile::tempdir().expect("temp directory");
        std::fs::write(
            temp.path().join("go.mod"),
            "module example.com/cachedflow\n\ngo 1.22\n",
        )
        .expect("write go.mod");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\n\nfunc source() string { return \"secret\" }\n\nfunc pass(value string) string { return value }\n\nfunc sink(value string) {}\n\nfunc main() {\n\tsink(pass(source()))\n}\n",
        )
        .expect("write Go source");
        let loaded = load_config(temp.path()).expect("default config loads");
        let cache = Cache::default_for_repo(temp.path(), true);
        let plan = AnalysisPlan::from_capability_names_for_test(&["dataflow"]);
        let run = || {
            AnalysisKernel::run(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("kernel should run")
        };
        let spec = FlowSpec::new()
            .source(FlowSource::call_result("source"))
            .sink(FlowSink::call_argument("sink", 0));

        let computed = run();
        if !crate::go::semantic::process::typed_frontend_loaded_for_tests(&computed.db) {
            eprintln!("skipping: the typed Go frontend loaded no package here");
            return;
        }
        for provider in call_cache::CACHED_PROVIDERS {
            assert_eq!(
                provider_output(&computed, provider).cache_stats.hits,
                0,
                "{provider} computes on the first run"
            );
        }
        let computed_answer = crate::flow_queries::flows(&computed.db, &spec);
        assert_eq!(
            computed_answer.flows.len(),
            1,
            "the source reaches the sink through pass"
        );

        let restored = run();
        for provider in call_cache::CACHED_PROVIDERS {
            let row = provider_output(&restored, provider);
            if call_cache::restores(provider, &plan) {
                assert_eq!(row.cache_stats.hits, 1, "{provider} is restored");
            }
            assert_eq!(
                row.output_digest,
                provider_output(&computed, provider).output_digest,
                "{provider} reports the computing run's digest"
            );
        }
        assert!(
            restored.db.mir_bodies().is_empty(),
            "nothing below the call facts ran"
        );
        assert_eq!(
            restored
                .db
                .go_flow_program()
                .map(|program| program.digest()),
            computed
                .db
                .go_flow_program()
                .map(|program| program.digest()),
            "the restoring run loads the same flow programs"
        );
        assert_eq!(
            crate::flow_queries::flows(&restored.db, &spec),
            computed_answer
        );
        assert_eq!(restored.diagnostics, computed.diagnostics);
    }

    fn provider_output<'a>(
        output: &'a KernelOutput,
        provider_id: &str,
    ) -> &'a crate::analysis_kernel::incremental::ProviderOutputMeta {
        output
            .run_report
            .provider_outputs
            .iter()
            .find(|row| row.provider_id == provider_id)
            .unwrap_or_else(|| panic!("missing provider output row {provider_id}"))
    }

    fn rule_with_views(
        id: &'static str,
        kind: crate::core::RuleKind,
        capabilities: crate::core::Capabilities,
        views: &[(&'static str, &'static str)],
    ) -> crate::core::Rule {
        let requirements = views
            .iter()
            .map(|&(view_type, capability)| {
                crate::rule_manifest::FactViewRequirement::generated(
                    view_type, view_type, capability, "view",
                )
            })
            .collect();
        crate::core::Rule::from_parts_with_fact_views(
            move || crate::core::RuleMeta {
                id: id.to_string(),
                description: id.to_string(),
                severity: crate::diagnostics::Severity::Warn,
                kind,
            },
            move || capabilities,
            requirements,
            |_db, _ctx| Ok(()),
        )
    }

    fn succeeded_providers(output: &KernelOutput) -> Vec<&str> {
        output
            .run_report
            .provider_outcomes
            .iter()
            .filter(|outcome| outcome.status == ProviderOutcomeStatus::Succeeded)
            .map(|outcome| outcome.provider_id.as_str())
            .collect()
    }

    fn write_lifecycle_heavy_repo(root: &Path) {
        std::fs::write(
            root.join("go.mod"),
            "module example.com/demand\n\ngo 1.22\n",
        )
        .expect("write go.mod");
        std::fs::write(root.join("go.sum"), "").expect("write go.sum");
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"demand","version":"1.0.0"}"#,
        )
        .expect("write package.json");
        std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")
            .expect("write pnpm-lock.yaml");
        std::fs::write(root.join("tsconfig.json"), r#"{"compilerOptions":{}}"#)
            .expect("write tsconfig.json");
        let ext_dir = root.join(".polint/extensions/demo");
        std::fs::create_dir_all(&ext_dir).expect("create extension dir");
        std::fs::write(
            ext_dir.join("extension.toml"),
            "name = \"demo\"\nversion = \"1.0.0\"\n",
        )
        .expect("write extension manifest");
        std::fs::create_dir_all(root.join("src")).expect("create src dir");
        std::fs::write(
            root.join("src/main.go"),
            "package main\n\nimport \"fmt\"\n\ntype Widget struct{ Name string }\n\nfunc main() {\n\tfmt.Println(\"hello\")\n}\n",
        )
        .expect("write main.go");
        std::fs::write(
            root.join("src/app.tsx"),
            "import { helper } from './util';\n\nexport class Service {}\n\nexport function Button() {\n  return <button aria-label=\"save\">{helper('ok')}</button>;\n}\n",
        )
        .expect("write app.tsx");
        std::fs::write(
            root.join("src/util.ts"),
            "export function helper(label: string): string {\n  return label;\n}\n",
        )
        .expect("write util.ts");
    }

    #[test]
    fn lazy_input_snapshot_and_single_source_digest_behavior_across_disposable_and_full_paths() {
        let temp = tempfile::tempdir().expect("temp directory");
        write_lifecycle_heavy_repo(temp.path());
        let loaded = load_config(temp.path()).expect("config loads");
        let source_rule = rule_with_views(
            "local/source-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("SourceFiles", "syntax")],
        );
        let review_rule = rule_with_views(
            "local/review-only",
            crate::core::RuleKind::Review,
            crate::core::Capabilities::new().changeset(),
            &[("ChangedFiles", "changeset")],
        );
        let imports_rule = rule_with_views(
            "local/imports-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().imports(),
            &[("Imports", "imports")],
        );
        let literals_rule = rule_with_views(
            "local/literals-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().string_literals(),
            &[("StringLiterals", "string_literals")],
        );
        let metrics_rule = rule_with_views(
            "local/metrics-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().file_metrics(),
            &[("FileMetrics", "file_metrics")],
        );

        let manifest_ids: Vec<&'static str> = AnalysisKernel::provider_manifests()
            .iter()
            .map(|manifest| manifest.id)
            .collect();

        for (label, rules) in [
            ("source", vec![source_rule.clone()]),
            ("review", vec![review_rule]),
            ("imports", vec![imports_rule]),
            ("literals", vec![literals_rule]),
            ("metrics", vec![metrics_rule]),
        ] {
            let plan = AnalysisPlan::from_rules(&rules, None, &std::collections::BTreeMap::new());
            let cache_dir = temp.path().join(format!("cache-disposable-{label}"));
            let cache = Cache::new(cache_dir.clone(), true);
            let snapshot_before = input_snapshot_build_calls_for_test();
            let probes_before = lifecycle_probe_calls_for_test();
            let projections_before = source_summary_projection_calls_for_test();

            let output =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &cache,
                    config_digest: "config",
                    rule_digest: "rules",
                    plan: &plan,
                    parallel: false,
                })
                .expect("disposable shallow rule check should run");

            assert_eq!(
                input_snapshot_build_calls_for_test() - snapshot_before,
                0,
                "{label}: disposable shallow check must not construct InputSnapshot"
            );
            assert_eq!(
                lifecycle_probe_calls_for_test() - probes_before,
                0,
                "{label}: disposable shallow check must not run lifecycle probes"
            );
            assert_eq!(
                source_summary_projection_calls_for_test() - projections_before,
                0,
                "{label}: disposable shallow check must omit fallback source digest projection"
            );
            assert!(
                output.run_report.input_snapshot().is_none(),
                "{label}: disposable shallow check leaves input_snapshot absent"
            );
            let source_row = provider_output(&output, "polint.source");
            assert!(
                !source_row.output_digest.value.is_empty(),
                "{label}: source output digest must never be empty"
            );
            assert_eq!(
                output
                    .run_report
                    .provider_outcomes
                    .iter()
                    .map(|row| row.provider_id.as_str())
                    .collect::<Vec<_>>(),
                manifest_ids,
                "{label}: provider_outcomes must preserve manifest order"
            );
            assert_eq!(
                output
                    .run_report
                    .provider_outputs
                    .iter()
                    .map(|row| row.provider_id.as_str())
                    .collect::<Vec<_>>(),
                manifest_ids,
                "{label}: provider_outputs must preserve manifest order"
            );
            assert_eq!(
                output
                    .run_report
                    .provider_telemetry
                    .iter()
                    .map(|row| row.provider_id.as_str())
                    .collect::<Vec<_>>(),
                manifest_ids,
                "{label}: provider_telemetry must preserve manifest order"
            );
            if matches!(label, "source" | "review") {
                assert_eq!(succeeded_providers(&output), vec!["polint.source"]);
                let analysis_dir = cache_dir.join("analysis");
                let cached_count = std::fs::read_dir(&analysis_dir)
                    .map(|entries| entries.count())
                    .unwrap_or(0);
                assert_eq!(
                    cached_count, 0,
                    "{label}: source/review run must write zero syntax cache records"
                );
            }
        }

        // Full AnalysisKernel::run, forced validation, semantic store, and deep plans
        // must construct InputSnapshot once and project polint.source at most once.
        let source_plan = AnalysisPlan::from_rules(
            std::slice::from_ref(&source_rule),
            None,
            &std::collections::BTreeMap::new(),
        );

        let snapshot_before = input_snapshot_build_calls_for_test();
        let projections_before = source_summary_projection_calls_for_test();
        let eager_cache = Cache::new(temp.path().join("cache-eager"), true);
        let eager_output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &eager_cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &source_plan,
            parallel: false,
        })
        .expect("eager run should succeed");
        assert_eq!(input_snapshot_build_calls_for_test() - snapshot_before, 1);
        assert_eq!(
            source_summary_projection_calls_for_test() - projections_before,
            1,
            "eager run must compute polint.source summary projection at most once"
        );
        assert!(eager_output.run_report.input_snapshot().is_some());

        let snapshot_before = input_snapshot_build_calls_for_test();
        let projections_before = source_summary_projection_calls_for_test();
        let validated_cache = Cache::new(temp.path().join("cache-validated"), true);
        let validated_output =
            AnalysisKernel::run_for_rule_check_with_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &validated_cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &source_plan,
                parallel: false,
            })
            .expect("validated rule check should succeed");
        assert_eq!(input_snapshot_build_calls_for_test() - snapshot_before, 1);
        assert_eq!(
            source_summary_projection_calls_for_test() - projections_before,
            1,
            "validated rule check must compute polint.source summary projection at most once"
        );
        assert!(validated_output.run_report.input_snapshot().is_some());
        assert_eq!(
            provider_output(&validated_output, "polint.source").output_digest,
            provider_output(&eager_output, "polint.source").output_digest,
            "validated deferred source digest must equal eager canonical digest"
        );

        let snapshot_before = input_snapshot_build_calls_for_test();
        let projections_before = source_summary_projection_calls_for_test();
        let store_cache = Cache::new(temp.path().join("cache-store"), true)
            .with_semantic_store_enabled_for_test();
        let store_output =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &store_cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &source_plan,
                parallel: false,
            })
            .expect("semantic-store rule check should succeed");
        assert_eq!(input_snapshot_build_calls_for_test() - snapshot_before, 1);
        assert_eq!(
            source_summary_projection_calls_for_test() - projections_before,
            1
        );
        assert!(store_output.run_report.input_snapshot().is_some());

        let resolved_rule = rule_with_views(
            "local/resolved",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().resolved_imports(),
            &[("ResolvedImports", "resolved_imports")],
        );
        let resolved_plan =
            AnalysisPlan::from_rules(&[resolved_rule], None, &std::collections::BTreeMap::new());
        let snapshot_before = input_snapshot_build_calls_for_test();
        let projections_before = source_summary_projection_calls_for_test();
        let deep_cache = Cache::new(temp.path().join("cache-deep"), true);
        let deep_output =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &deep_cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &resolved_plan,
                parallel: false,
            })
            .expect("deep rule check should succeed");
        assert_eq!(input_snapshot_build_calls_for_test() - snapshot_before, 1);
        assert_eq!(
            source_summary_projection_calls_for_test() - projections_before,
            1
        );
        assert!(deep_output.run_report.input_snapshot().is_some());
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn provider_scheduling_isolates_views_legacy_metadata_and_blocked_siblings() {
        let temp = tempfile::tempdir().expect("temp directory");
        write_lifecycle_heavy_repo(temp.path());
        let loaded = load_config(temp.path()).expect("config loads");
        let run_rules = |rules: &[crate::core::Rule]| -> KernelOutput {
            let plan = AnalysisPlan::from_rules(rules, None, &std::collections::BTreeMap::new());
            let cache = Cache::default_for_repo(temp.path(), false);
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
            .expect("rule check should succeed")
        };

        let source_rule = rule_with_views(
            "local/source",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("SourceFiles", "syntax")],
        );
        assert_eq!(
            succeeded_providers(&run_rules(std::slice::from_ref(&source_rule))),
            vec!["polint.source"]
        );

        let go_decls_rule = rule_with_views(
            "local/go-decls",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("GoTypeDecls", "syntax")],
        );
        let go_output = run_rules(&[go_decls_rule]);
        assert_eq!(
            succeeded_providers(&go_output),
            vec!["polint.source", "polint.go.syntax"]
        );
        assert!(!go_output.db.go_types().is_empty());

        let ts_classes_rule = rule_with_views(
            "local/ts-classes",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().ts_classes(),
            &[("TsClasses", "ts_classes")],
        );
        let ts_output = run_rules(&[ts_classes_rule]);
        assert_eq!(
            succeeded_providers(&ts_output),
            vec!["polint.source", "polint.ts.syntax"]
        );
        assert!(!ts_output.db.ts_classes().is_empty());

        let legacy_syntax_rule = rule_with_views(
            "local/legacy-syntax",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[],
        );
        assert_eq!(
            succeeded_providers(&run_rules(&[legacy_syntax_rule])),
            vec!["polint.source", "polint.go.syntax", "polint.ts.syntax"]
        );

        let unknown_view_rule = rule_with_views(
            "local/unknown-view",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("FutureUnknownView", "syntax")],
        );
        assert_eq!(
            succeeded_providers(&run_rules(&[unknown_view_rule])),
            vec!["polint.source", "polint.go.syntax", "polint.ts.syntax"]
        );

        let unsupported_hard_rule = rule_with_views(
            "local/unsupported-hard",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().cfg().calls(),
            &[("Cfg", "cfg"), ("Calls", "calls")],
        );
        let mixed_output = run_rules(&[source_rule.clone(), unsupported_hard_rule]);
        assert_eq!(
            succeeded_providers(&mixed_output),
            vec!["polint.source"],
            "a rule with an unsupported hard capability must not pull deep or syntax providers"
        );

        let full_run_plan =
            AnalysisPlan::from_rules(&[source_rule], None, &std::collections::BTreeMap::new());
        let full_run_cache = Cache::default_for_repo(temp.path(), false);
        let full_run = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &full_run_cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &full_run_plan,
            parallel: false,
        })
        .expect("non-rule-check AnalysisKernel::run should succeed");
        assert_eq!(
            succeeded_providers(&full_run),
            vec![
                "polint.source",
                "polint.go.syntax",
                "polint.ts.syntax",
                "polint.module_graph",
                "polint.symbol_graph",
                "polint.metrics",
            ],
            "non-rule-check AnalysisKernel::run preserves baseline providers for non-empty plans"
        );
    }

    #[test]
    fn failed_go_syntax_blocks_packages_rule_without_blocking_source_only_sibling() {
        let source_rule = rule_with_views(
            "local/source-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("SourceFiles", "syntax")],
        );
        let packages_rule = rule_with_views(
            "local/packages-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("Packages", "syntax")],
        );
        let plan = AnalysisPlan::from_rules(
            &[source_rule, packages_rule],
            None,
            &std::collections::BTreeMap::new(),
        );
        let active_demand = plan.active_demand();
        let enabled = providers_enabled_by_demand(&active_demand);
        let mut tracker =
            ProviderOutcomeTracker::from_manifests(AnalysisKernel::provider_manifests(), &enabled)
                .expect("tracker initializes");
        let source_manifest = AnalysisKernel::provider_manifest("polint.source");
        tracker
            .record_success(
                "polint.source",
                incremental::provider_output_identity_from_manifest(
                    source_manifest,
                    incremental::Digest::skipped_in_memory_output("polint.source"),
                ),
            )
            .expect("source success records");
        tracker
            .record_failure(
                "polint.go.syntax",
                ProviderOutcomeStatus::Failed,
                ProviderFailureStage::Execution,
                ProviderFailureReason::ExecutionFailed,
            )
            .expect("go.syntax failure records");
        let outcomes = tracker
            .seal(&ValidationDowngrades::default())
            .expect("tracker seals");
        let db = AnalysisDb::new();

        let (blocked_rules, cap_diags, _unavailable) =
            AnalysisKernel::runtime_capability_blockers(&plan, &db, &outcomes);
        assert!(
            blocked_rules.contains("local/packages-only"),
            "packages rule must be blocked when polint.go.syntax fails"
        );
        assert!(
            !blocked_rules.contains("local/source-only"),
            "source-only sibling sharing syntax bit must not be blocked when polint.go.syntax fails"
        );
        assert_eq!(cap_diags.len(), 1);
        assert!(
            cap_diags[0]
                .evidence
                .iter()
                .any(|item| item.label == "rule" && item.value == "local/packages-only")
        );

        let completeness = completeness::view_from_run(&plan, &db, &outcomes, &cap_diags);
        let source_view = completeness.for_rule("local/source-only");
        assert!(source_view.is_complete());
        assert_eq!(
            source_view.status_for("syntax"),
            crate::core::CapabilityCompletenessStatus::Complete
        );

        let packages_view = completeness.for_rule("local/packages-only");
        assert!(!packages_view.is_complete());
        assert_eq!(
            packages_view.status_for("syntax"),
            crate::core::CapabilityCompletenessStatus::ProviderFailed
        );
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn malformed_sources_emit_parser_diagnostics_only_for_requested_parsers_and_preserve_load_diagnostics()
     {
        let temp = tempfile::tempdir().expect("temp directory");
        std::fs::write(
            temp.path().join(".polint.toml"),
            "[workspace]\ninclude = [\"**/*.go\", \"**/*.ts\"]\nexclude = []\n",
        )
        .expect("write config");
        std::fs::write(
            temp.path().join("broken.go"),
            "package main\nfunc broken( {\n",
        )
        .expect("write malformed Go");
        std::fs::write(temp.path().join("broken.ts"), "export function broken( {\n")
            .expect("write malformed TS");

        let loaded = load_config(temp.path()).expect("config loads");
        let cache = Cache::default_for_repo(temp.path(), false);

        let run_diags = |plan: &AnalysisPlan, rule_check: bool| -> Vec<String> {
            let input = KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan,
                parallel: false,
            };
            let output = if rule_check {
                AnalysisKernel::run_for_rule_check_without_validation_for_test(input)
            } else {
                AnalysisKernel::run(input)
            }
            .expect("kernel should run");
            output
                .diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.rule_id)
                .collect()
        };

        let source_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/source",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().syntax(),
                &[("SourceFiles", "syntax")],
            )],
            None,
            &std::collections::BTreeMap::new(),
        );
        let source_diags = run_diags(&source_plan, true);
        assert!(
            !source_diags
                .iter()
                .any(|id| id == "parser/go" || id == "parser/ts"),
            "source-only check must not emit unrelated parser diagnostics"
        );

        let invalid_utf8 = tempfile::tempdir().expect("invalid utf8 temp directory");
        std::fs::write(
            invalid_utf8.path().join(".polint.toml"),
            "[workspace]\ninclude = [\"**/*.go\"]\nexclude = []\n",
        )
        .expect("write invalid utf8 config");
        std::fs::write(
            invalid_utf8.path().join("bad.go"),
            [0xff_u8, 0xfe_u8, 0xfd_u8],
        )
        .expect("write non-UTF-8 Go file");
        let invalid_loaded = load_config(invalid_utf8.path()).expect("config loads");
        let invalid_cache = Cache::default_for_repo(invalid_utf8.path(), false);
        assert!(
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &invalid_loaded,
                cache: &invalid_cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &source_plan,
                parallel: false,
            })
            .is_err(),
            "source-only check must still propagate file load errors"
        );

        let packages_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/packages",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().syntax(),
                &[("Packages", "syntax")],
            )],
            None,
            &std::collections::BTreeMap::new(),
        );
        let packages_diags = run_diags(&packages_plan, true);
        assert!(packages_diags.iter().any(|id| id == "parser/go"));
        assert!(!packages_diags.iter().any(|id| id == "parser/ts"));

        let ts_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/ts-classes",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().ts_classes(),
                &[("TsClasses", "ts_classes")],
            )],
            None,
            &std::collections::BTreeMap::new(),
        );
        let ts_diags = run_diags(&ts_plan, true);
        assert!(!ts_diags.iter().any(|id| id == "parser/go"));
        assert!(ts_diags.iter().any(|id| id == "parser/ts"));

        let functions_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/functions",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().syntax(),
                &[("Functions", "syntax")],
            )],
            None,
            &std::collections::BTreeMap::new(),
        );
        let functions_diags = run_diags(&functions_plan, true);
        assert!(functions_diags.iter().any(|id| id == "parser/go"));
        assert!(functions_diags.iter().any(|id| id == "parser/ts"));

        let empty_diags = run_diags(&AnalysisPlan::empty(), false);
        assert!(empty_diags.iter().any(|id| id == "parser/go"));
        assert!(empty_diags.iter().any(|id| id == "parser/ts"));
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn early_source_metadata_deferral_matches_eager_kernel_allocation_order() {
        let temp = tempfile::tempdir().expect("temp directory");
        write_lifecycle_heavy_repo(temp.path());
        let loaded = load_config(temp.path()).expect("config loads");
        let full_syntax_plan = AnalysisPlan::from_rules(
            &[
                rule_with_views(
                    "local/coarse-syntax",
                    crate::core::RuleKind::Check,
                    crate::core::Capabilities::new().syntax(),
                    &[],
                ),
                rule_with_views(
                    "local/metrics",
                    crate::core::RuleKind::Check,
                    crate::core::Capabilities::new().file_metrics(),
                    &[("FileMetrics", "file_metrics")],
                ),
            ],
            None,
            &std::collections::BTreeMap::new(),
        );
        let cache = Cache::default_for_repo(temp.path(), false);

        let eager = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &full_syntax_plan,
            parallel: false,
        })
        .expect("eager run should succeed");
        let mut deferred =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &full_syntax_plan,
                parallel: false,
            })
            .expect("deferred rule check should succeed");

        assert!(deferred.db.has_deferred_source_file_metadata());
        assert_eq!(
            deferred
                .db
                .files()
                .iter()
                .map(|file| (file.id, file.relative_path.as_str()))
                .collect::<Vec<_>>(),
            eager
                .db
                .files()
                .iter()
                .map(|file| (file.id, file.relative_path.as_str()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            deferred.db.fact_meta().row_count() + deferred.db.deferred_syntax_metadata_len(),
            eager.db.fact_meta().row_count()
        );

        deferred.db.record_deferred_syntax_metadata();
        let rows = |db: &AnalysisDb| -> Vec<(FactRef, String, String, &'static str)> {
            db.fact_meta()
                .rows()
                .map(|(reference, meta)| {
                    (
                        reference,
                        db.resolve_stable_key(meta.stable_key).to_string(),
                        meta.payload_digest.clone(),
                        meta.producer_id,
                    )
                })
                .collect()
        };
        assert_eq!(rows(&deferred.db), rows(&eager.db));

        // Narrow FileMetrics-only check projects only SourceFile, Function, and metric metadata
        // while keeping those families identical to the eager run.
        let narrow_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/metrics",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().file_metrics(),
                &[("FileMetrics", "file_metrics")],
            )],
            None,
            &std::collections::BTreeMap::new(),
        );
        let mut narrow =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &narrow_plan,
                parallel: false,
            })
            .expect("narrow metrics rule check should succeed");
        assert!(narrow.db.has_deferred_source_file_metadata());
        assert!(narrow.db.packages().is_empty());
        assert!(narrow.db.imports().is_empty());
        assert!(narrow.db.string_literals().is_empty());
        assert!(narrow.db.ts_classes().is_empty());
        assert!(narrow.db.ts_components().is_empty());
        assert!(narrow.db.jsx_attributes().is_empty());
        assert!(narrow.db.go_types().is_empty());
        assert_eq!(narrow.db.functions().len(), eager.db.functions().len());
        narrow.db.record_deferred_syntax_metadata();
        let expected_narrow_rows: Vec<_> = rows(&eager.db)
            .into_iter()
            .filter(|(reference, _, _, _)| {
                matches!(
                    reference.family,
                    FactFamily::SourceFile
                        | FactFamily::Function
                        | FactFamily::FileMetric
                        | FactFamily::FunctionMetric
                        | FactFamily::ComplexityMetric
                )
            })
            .collect();
        assert_eq!(rows(&narrow.db), expected_narrow_rows);
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn syntax_restore_mask_cache_transitions_across_bucket_counts_and_fallbacks() {
        use crate::analysis_api::syntax_shard_bucket;

        fn syntax_row_count(db: &AnalysisDb) -> usize {
            db.packages().len()
                + db.functions().len()
                + db.imports().len()
                + db.branches().len()
                + db.tests().len()
                + db.coverage().len()
                + db.ts_components().len()
                + db.ts_classes().len()
                + db.string_literals().len()
                + db.jsx_attributes().len()
                + db.go_types().len()
        }

        fn json<T: serde::Serialize>(facts: &[T]) -> String {
            serde_json::to_string(facts).expect("facts serialize")
        }

        fn cache_stats_for(output: &KernelOutput, provider_id: &str) -> CacheStats {
            output
                .run_report
                .provider_telemetry
                .iter()
                .find(|row| row.provider_id == provider_id)
                .map(|row| row.cache_stats.clone())
                .expect("provider telemetry row")
        }

        fn parser_diags(output: &KernelOutput) -> Vec<(String, String, String)> {
            output
                .diagnostics
                .iter()
                .filter(|diag| diag.rule_id == "parser/go" || diag.rule_id == "parser/ts")
                .map(|diag| {
                    (
                        diag.rule_id.clone(),
                        diag.file.clone(),
                        diag.message.clone(),
                    )
                })
                .collect()
        }

        fn find_paths_for_buckets(prefix: &str, ext: &str, target_buckets: usize) -> Vec<String> {
            let mut seen = BTreeSet::new();
            let mut paths = Vec::with_capacity(target_buckets);
            let mut index = 0usize;
            while seen.len() < target_buckets {
                let candidate = format!("{prefix}/item_{index:03}.{ext}");
                let bucket = syntax_shard_bucket(&candidate);
                if seen.insert(bucket) {
                    paths.push(candidate);
                }
                index += 1;
            }
            paths.sort();
            paths
        }

        let broad_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/broad-coarse",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new()
                    .syntax()
                    .imports()
                    .go_tests()
                    .branch_obligations()
                    .ts_components()
                    .ts_classes()
                    .string_literals()
                    .jsx_attributes()
                    .file_metrics()
                    .function_metrics()
                    .complexity_metrics(),
                &[],
            )],
            None,
            &BTreeMap::new(),
        );
        let imports_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/imports-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().imports(),
                &[("Imports", "imports")],
            )],
            None,
            &BTreeMap::new(),
        );
        let metrics_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/metrics-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new()
                    .file_metrics()
                    .function_metrics()
                    .complexity_metrics(),
                &[
                    ("FileMetrics", "file_metrics"),
                    ("FunctionMetrics", "function_metrics"),
                    ("ComplexityMetrics", "complexity_metrics"),
                ],
            )],
            None,
            &BTreeMap::new(),
        );
        let literals_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/literals-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().string_literals(),
                &[("StringLiterals", "string_literals")],
            )],
            None,
            &BTreeMap::new(),
        );
        let go_tests_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/go-tests-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().go_tests(),
                &[("GoTests", "go_tests")],
            )],
            None,
            &BTreeMap::new(),
        );
        let branches_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/branches-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().branch_obligations(),
                &[("BranchObligations", "branch_obligations")],
            )],
            None,
            &BTreeMap::new(),
        );
        let go_decls_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/go-decls-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().syntax(),
                &[("GoTypeDecls", "syntax")],
            )],
            None,
            &BTreeMap::new(),
        );
        let ts_components_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/ts-components-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().ts_components(),
                &[("TsComponents", "ts_components")],
            )],
            None,
            &BTreeMap::new(),
        );
        let ts_classes_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/ts-classes-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().ts_classes(),
                &[("TsClasses", "ts_classes")],
            )],
            None,
            &BTreeMap::new(),
        );
        let jsx_plan = AnalysisPlan::from_rules(
            &[rule_with_views(
                "local/jsx-only",
                crate::core::RuleKind::Check,
                crate::core::Capabilities::new().jsx_attributes(),
                &[("JsxAttributes", "jsx_attributes")],
            )],
            None,
            &BTreeMap::new(),
        );

        for bucket_count in [1usize, 10, 32] {
            let temp = tempfile::tempdir().expect("tempdir");
            let repo = temp.path().join("repo");
            std::fs::create_dir_all(&repo).expect("create repo");
            std::fs::write(
                repo.join(".polint.toml"),
                "[workspace]\ninclude = [\"**/*.go\", \"**/*.ts\", \"**/*.tsx\"]\nexclude = []\n",
            )
            .expect("write config");

            let go_paths = find_paths_for_buckets("go_pkg", "go", bucket_count);
            for (idx, rel) in go_paths.iter().enumerate() {
                let full_path = repo.join(rel);
                if let Some(parent) = full_path.parent() {
                    std::fs::create_dir_all(parent).expect("mkdir go");
                }
                let src = if idx == 0 && bucket_count > 1 {
                    format!(
                        "package p{idx}\nimport \"fmt\"\ntype Model{idx} struct {{ Name string }}\nfunc Run{idx}(n int) error {{\n\tif n > 0 {{ fmt.Println(\"pos-{idx}\") }}\n\treturn nil\n}}\nfunc Broken{idx}( {{\n"
                    )
                } else {
                    format!(
                        "package p{idx}\nimport \"fmt\"\ntype Model{idx} struct {{ Name string }}\nfunc Run{idx}(n int) error {{\n\tif n > 0 {{ fmt.Println(\"pos-{idx}\") }}\n\tif n < 0 {{ fmt.Println(\"neg-{idx}\") }}\n\treturn nil\n}}\n"
                    )
                };
                std::fs::write(&full_path, src).expect("write go file");
            }
            // Add a companion Go test file in the same bucket as the first file so bucket_count stays exact.
            let first_go_bucket = syntax_shard_bucket(&go_paths[0]);
            let mut test_idx = 0usize;
            let go_test_rel = loop {
                let candidate = format!("go_pkg/suite_{test_idx}_test.go");
                if syntax_shard_bucket(&candidate) == first_go_bucket {
                    break candidate;
                }
                test_idx += 1;
            };
            std::fs::write(
                repo.join(&go_test_rel),
                "package p0\nimport \"testing\"\nfunc TestRun0(t *testing.T) {\n\tt.Run(\"ok\", func(t *testing.T) { if false { t.Fatal(\"fail\") } })\n}\n",
            )
            .expect("write go test");

            let ts_paths = find_paths_for_buckets("web", "tsx", bucket_count);
            for (idx, rel) in ts_paths.iter().enumerate() {
                let full_path = repo.join(rel);
                if let Some(parent) = full_path.parent() {
                    std::fs::create_dir_all(parent).expect("mkdir ts");
                }
                let src = if idx == 0 && bucket_count > 1 {
                    format!(
                        "import {{ dep }} from './dep-{idx}';\nexport class Box{idx} {{}}\nexport function Card{idx}() {{ return <div data-id=\"c-{idx}\">{{dep}}</div>; }}\nexport function broken{idx}( {{\n"
                    )
                } else {
                    format!(
                        "import {{ dep }} from './dep-{idx}';\nexport class Box{idx} {{}}\nexport function Card{idx}() {{ return <div data-id=\"c-{idx}\" aria-label=\"lbl-{idx}\">{{dep}}</div>; }}\nexport function helper{idx}(v: number) {{ return v > 0 ? \"hi-{idx}\" : \"lo-{idx}\"; }}\n"
                    )
                };
                std::fs::write(&full_path, src).expect("write ts file");
            }

            let loaded = load_config(&repo).expect("config loads");
            let uncached = Cache::new("", false);
            let full_uncached =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &uncached,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &broad_plan,
                    parallel: true,
                })
                .expect("uncached full run");
            let full_rows = syntax_row_count(&full_uncached.db);
            assert!(full_rows > 0);

            // 1. Narrow cold -> Narrow warm -> Broad warm (same cache!).
            let narrow_first_cache = Cache::new(
                temp.path().join(format!("narrow-first-{bucket_count}")),
                true,
            );
            let narrow_cold =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &narrow_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &imports_plan,
                    parallel: true,
                })
                .expect("narrow cold run");
            assert_eq!(
                cache_stats_for(&narrow_cold, "polint.go.syntax").misses,
                bucket_count as u64
            );
            assert_eq!(
                cache_stats_for(&narrow_cold, "polint.ts.syntax").misses,
                bucket_count as u64
            );
            assert!(
                syntax_row_count(&narrow_cold.db) * 10 <= full_rows * 7,
                "imports-only narrow restore must cut restored rows by at least 30%"
            );
            assert_eq!(
                json(narrow_cold.db.imports()),
                json(full_uncached.db.imports())
            );
            assert!(narrow_cold.db.packages().is_empty());
            assert!(narrow_cold.db.functions().is_empty());
            assert!(narrow_cold.db.string_literals().is_empty());
            assert_eq!(parser_diags(&narrow_cold), parser_diags(&full_uncached));
            assert_eq!(
                provider_output(&narrow_cold, "polint.go.syntax").output_digest,
                provider_output(&full_uncached, "polint.go.syntax").output_digest
            );
            assert_eq!(
                provider_output(&narrow_cold, "polint.ts.syntax").output_digest,
                provider_output(&full_uncached, "polint.ts.syntax").output_digest
            );

            let narrow_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &narrow_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &imports_plan,
                    parallel: true,
                })
                .expect("narrow warm run");
            assert_eq!(
                cache_stats_for(&narrow_warm, "polint.go.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(cache_stats_for(&narrow_warm, "polint.go.syntax").misses, 0);
            assert_eq!(
                cache_stats_for(&narrow_warm, "polint.ts.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(cache_stats_for(&narrow_warm, "polint.ts.syntax").misses, 0);
            assert_eq!(
                json(narrow_warm.db.imports()),
                json(full_uncached.db.imports())
            );
            assert_eq!(parser_diags(&narrow_warm), parser_diags(&full_uncached));

            // Broad run immediately following narrow cold/warm MUST hit every cached shard
            // and restore ALL syntax families identically to uncached full!
            let broad_after_narrow =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &narrow_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &broad_plan,
                    parallel: true,
                })
                .expect("broad warm after narrow");
            assert_eq!(
                cache_stats_for(&broad_after_narrow, "polint.go.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                cache_stats_for(&broad_after_narrow, "polint.go.syntax").misses,
                0
            );
            assert_eq!(
                cache_stats_for(&broad_after_narrow, "polint.ts.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                cache_stats_for(&broad_after_narrow, "polint.ts.syntax").misses,
                0
            );
            assert_eq!(
                json(broad_after_narrow.db.packages()),
                json(full_uncached.db.packages())
            );
            assert_eq!(
                json(broad_after_narrow.db.functions()),
                json(full_uncached.db.functions())
            );
            assert_eq!(
                json(broad_after_narrow.db.imports()),
                json(full_uncached.db.imports())
            );
            assert_eq!(
                json(broad_after_narrow.db.branches()),
                json(full_uncached.db.branches())
            );
            assert_eq!(
                json(broad_after_narrow.db.tests()),
                json(full_uncached.db.tests())
            );
            assert_eq!(
                json(broad_after_narrow.db.go_types()),
                json(full_uncached.db.go_types())
            );
            assert_eq!(
                json(broad_after_narrow.db.ts_components()),
                json(full_uncached.db.ts_components())
            );
            assert_eq!(
                json(broad_after_narrow.db.ts_classes()),
                json(full_uncached.db.ts_classes())
            );
            assert_eq!(
                json(broad_after_narrow.db.string_literals()),
                json(full_uncached.db.string_literals())
            );
            assert_eq!(
                json(broad_after_narrow.db.jsx_attributes()),
                json(full_uncached.db.jsx_attributes())
            );
            assert_eq!(
                json(broad_after_narrow.db.file_metrics()),
                json(full_uncached.db.file_metrics())
            );
            assert_eq!(
                json(broad_after_narrow.db.function_metrics()),
                json(full_uncached.db.function_metrics())
            );
            assert_eq!(
                json(broad_after_narrow.db.complexity_metrics()),
                json(full_uncached.db.complexity_metrics())
            );
            assert_eq!(
                parser_diags(&broad_after_narrow),
                parser_diags(&full_uncached)
            );

            // 2. Broad cold -> Narrow warm across every narrow view (checking IDs, joins, hits).
            let broad_first_cache = Cache::new(
                temp.path().join(format!("broad-first-{bucket_count}")),
                true,
            );
            let _broad_cold =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &broad_plan,
                    parallel: true,
                })
                .expect("broad cold run");

            // Metrics warm after broad: functions + metrics match full, all other syntax empty.
            let metrics_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &metrics_plan,
                    parallel: true,
                })
                .expect("metrics warm");
            assert_eq!(
                cache_stats_for(&metrics_warm, "polint.go.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                cache_stats_for(&metrics_warm, "polint.ts.syntax").hits,
                bucket_count as u64
            );
            assert!(syntax_row_count(&metrics_warm.db) * 10 <= full_rows * 7);
            assert_eq!(
                json(metrics_warm.db.functions()),
                json(full_uncached.db.functions())
            );
            assert_eq!(
                json(metrics_warm.db.file_metrics()),
                json(full_uncached.db.file_metrics())
            );
            assert_eq!(
                json(metrics_warm.db.function_metrics()),
                json(full_uncached.db.function_metrics())
            );
            assert_eq!(
                json(metrics_warm.db.complexity_metrics()),
                json(full_uncached.db.complexity_metrics())
            );
            assert!(metrics_warm.db.imports().is_empty());
            assert!(metrics_warm.db.string_literals().is_empty());
            assert!(metrics_warm.db.jsx_attributes().is_empty());
            assert!(metrics_warm.db.branches().is_empty());
            assert!(metrics_warm.db.tests().is_empty());
            assert!(metrics_warm.db.go_types().is_empty());

            // StringLiterals warm after broad.
            let literals_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &literals_plan,
                    parallel: true,
                })
                .expect("literals warm");
            assert_eq!(
                cache_stats_for(&literals_warm, "polint.go.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                cache_stats_for(&literals_warm, "polint.ts.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                json(literals_warm.db.string_literals()),
                json(full_uncached.db.string_literals())
            );
            assert!(literals_warm.db.functions().is_empty());
            assert!(literals_warm.db.imports().is_empty());

            // GoTests, BranchObligations, GoTypeDecls warm after broad (Go-only provider).
            let go_tests_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &go_tests_plan,
                    parallel: true,
                })
                .expect("go tests warm");
            assert_eq!(
                cache_stats_for(&go_tests_warm, "polint.go.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                json(go_tests_warm.db.tests()),
                json(full_uncached.db.tests())
            );
            assert!(
                go_tests_warm
                    .db
                    .tests()
                    .iter()
                    .all(|test| test.function.is_some())
            );
            assert!(go_tests_warm.db.imports().is_empty());

            let branches_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &branches_plan,
                    parallel: true,
                })
                .expect("branches warm");
            assert_eq!(
                cache_stats_for(&branches_warm, "polint.go.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                json(branches_warm.db.branches()),
                json(full_uncached.db.branches())
            );
            assert!(
                branches_warm
                    .db
                    .branches()
                    .iter()
                    .all(|b| b.function.is_some())
            );
            assert!(branches_warm.db.imports().is_empty());

            let go_decls_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &go_decls_plan,
                    parallel: true,
                })
                .expect("go decls warm");
            assert_eq!(
                cache_stats_for(&go_decls_warm, "polint.go.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                json(go_decls_warm.db.go_types()),
                json(full_uncached.db.go_types())
            );
            assert!(go_decls_warm.db.functions().is_empty());
            assert!(go_decls_warm.db.imports().is_empty());

            // TsComponents, TsClasses, JsxAttributes warm after broad (TS-only provider).
            let ts_only_full_plan = AnalysisPlan::from_rules(
                &[rule_with_views(
                    "local/ts-components-full",
                    crate::core::RuleKind::Check,
                    crate::core::Capabilities::new().ts_components(),
                    &[("TsComponents", "ts_components")],
                )],
                None,
                &BTreeMap::new(),
            );
            let ts_only_validated =
                AnalysisKernel::run_for_rule_check_with_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &uncached,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &ts_only_full_plan,
                    parallel: true,
                })
                .expect("ts validated full");
            let ts_components_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &ts_components_plan,
                    parallel: true,
                })
                .expect("ts components warm");
            assert_eq!(
                cache_stats_for(&ts_components_warm, "polint.ts.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                json(ts_components_warm.db.ts_components()),
                json(ts_only_validated.db.ts_components())
            );
            assert!(
                ts_components_warm
                    .db
                    .ts_components()
                    .iter()
                    .filter(|comp| comp.name.starts_with("Card"))
                    .all(|comp| comp.function.is_some())
                    && ts_components_warm
                        .db
                        .ts_components()
                        .iter()
                        .any(|comp| comp.function.is_some())
            );
            assert!(ts_components_warm.db.ts_classes().is_empty());
            assert!(ts_components_warm.db.jsx_attributes().is_empty());

            let ts_classes_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &ts_classes_plan,
                    parallel: true,
                })
                .expect("ts classes warm");
            assert_eq!(
                cache_stats_for(&ts_classes_warm, "polint.ts.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                json(ts_classes_warm.db.ts_classes()),
                json(full_uncached.db.ts_classes())
            );
            assert!(ts_classes_warm.db.functions().is_empty());

            let jsx_warm =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &jsx_plan,
                    parallel: true,
                })
                .expect("jsx warm");
            assert_eq!(
                cache_stats_for(&jsx_warm, "polint.ts.syntax").hits,
                bucket_count as u64
            );
            assert_eq!(
                json(jsx_warm.db.jsx_attributes()),
                json(full_uncached.db.jsx_attributes())
            );
            assert!(jsx_warm.db.functions().is_empty());

            // 3. Conservative full-restore fallbacks on the smallest bucket case.
            if bucket_count == 1 {
                // Validation mode falls back to SyntaxRestoreMask::ALL.
                let validated =
                    AnalysisKernel::run_for_rule_check_with_validation_for_test(KernelInput {
                        loaded: &loaded,
                        cache: &broad_first_cache,
                        config_digest: "cfg",
                        rule_digest: "rules",
                        plan: &imports_plan,
                        parallel: false,
                    })
                    .expect("validated fallback");
                assert_eq!(syntax_row_count(&validated.db), full_rows);

                // Non-rule-check AnalysisKernel::run falls back to SyntaxRestoreMask::ALL.
                let non_rule_check = AnalysisKernel::run(KernelInput {
                    loaded: &loaded,
                    cache: &broad_first_cache,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &imports_plan,
                    parallel: false,
                })
                .expect("non-rule-check fallback");
                assert_eq!(syntax_row_count(&non_rule_check.db), full_rows);

                // Semantic store enabled falls back to SyntaxRestoreMask::ALL.
                let store_cache = Cache::new(temp.path().join("store-fallback"), true)
                    .with_semantic_store_enabled_for_test();
                let store_out =
                    AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                        loaded: &loaded,
                        cache: &store_cache,
                        config_digest: "cfg",
                        rule_digest: "rules",
                        plan: &imports_plan,
                        parallel: false,
                    })
                    .expect("semantic store fallback");
                assert_eq!(syntax_row_count(&store_out.db), full_rows);

                // Events, legacy coarse syntax, unknown view, and deep views fall back to ALL.
                for fallback_plan in [
                    AnalysisPlan::from_rules(
                        &[rule_with_views(
                            "local/events",
                            crate::core::RuleKind::Check,
                            crate::core::Capabilities::new().events(),
                            &[("Events", "events")],
                        )],
                        None,
                        &BTreeMap::new(),
                    ),
                    AnalysisPlan::from_rules(
                        &[rule_with_views(
                            "local/legacy",
                            crate::core::RuleKind::Check,
                            crate::core::Capabilities::new().syntax(),
                            &[],
                        )],
                        None,
                        &BTreeMap::new(),
                    ),
                    AnalysisPlan::from_rules(
                        &[rule_with_views(
                            "local/unknown",
                            crate::core::RuleKind::Check,
                            crate::core::Capabilities::new().syntax(),
                            &[("FutureUnknownView", "syntax")],
                        )],
                        None,
                        &BTreeMap::new(),
                    ),
                    AnalysisPlan::from_rules(
                        &[rule_with_views(
                            "local/module-graph",
                            crate::core::RuleKind::Check,
                            crate::core::Capabilities::new().module_graph(),
                            &[("ModuleGraphFacts", "module_graph")],
                        )],
                        None,
                        &BTreeMap::new(),
                    ),
                ] {
                    let out = AnalysisKernel::run_for_rule_check_without_validation_for_test(
                        KernelInput {
                            loaded: &loaded,
                            cache: &broad_first_cache,
                            config_digest: "cfg",
                            rule_digest: "rules",
                            plan: &fallback_plan,
                            parallel: false,
                        },
                    )
                    .expect("fallback plan runs");
                    assert_eq!(syntax_row_count(&out.db), full_rows);
                }

                // Corrupting a cached shard blob must be rejected by full validation
                // even during a narrow masked run, then healed cleanly for a broad run.
                let corrupt_cache_dir = temp.path().join("corrupt-check");
                let corrupt_cache = Cache::new(corrupt_cache_dir.clone(), true);
                let _prime =
                    AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                        loaded: &loaded,
                        cache: &corrupt_cache,
                        config_digest: "cfg",
                        rule_digest: "rules",
                        plan: &imports_plan,
                        parallel: false,
                    })
                    .expect("prime corrupt cache");
                let mut corrupted = 0usize;
                let blobs_dir = corrupt_cache_dir.join("layers/blobs");
                for entry in std::fs::read_dir(&blobs_dir).expect("read blobs dir") {
                    let path = entry.expect("blob entry").path();
                    if path.is_file() {
                        std::fs::write(&path, b"corrupted-syntax-shard-payload")
                            .expect("corrupt shard blob");
                        corrupted += 1;
                    }
                }
                assert!(corrupted >= 2, "expected Go and TS shard blobs on disk");
                let healed_narrow =
                    AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                        loaded: &loaded,
                        cache: &corrupt_cache,
                        config_digest: "cfg",
                        rule_digest: "rules",
                        plan: &imports_plan,
                        parallel: false,
                    })
                    .expect("narrow run heals corrupt shard");
                assert_eq!(
                    cache_stats_for(&healed_narrow, "polint.go.syntax").invalid_evicted_reads,
                    1
                );
                assert_eq!(
                    cache_stats_for(&healed_narrow, "polint.ts.syntax").invalid_evicted_reads,
                    1
                );
                assert_eq!(
                    json(healed_narrow.db.imports()),
                    json(full_uncached.db.imports())
                );
                let broad_after_heal =
                    AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                        loaded: &loaded,
                        cache: &corrupt_cache,
                        config_digest: "cfg",
                        rule_digest: "rules",
                        plan: &broad_plan,
                        parallel: false,
                    })
                    .expect("broad run hits healed full shard");
                assert_eq!(
                    cache_stats_for(&broad_after_heal, "polint.go.syntax").hits,
                    1
                );
                assert_eq!(
                    cache_stats_for(&broad_after_heal, "polint.ts.syntax").hits,
                    1
                );
                assert_eq!(syntax_row_count(&broad_after_heal.db), full_rows);
            }
        }
    }

    #[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
    #[test]
    fn masked_syntax_restore_embedded_thin_snapshot_and_shared_cache_parity() {
        use crate::analysis_api::{
            AnalysisCache, Digest, FileCacheBatch, FileCacheKeyParts, FileCacheReadOutcome,
            LayerCacheBatch, LayerCacheEntryDigests, LayerCacheKeyParts, LayerCachePrecision,
            LayerCacheReadOutcome, LayerCacheWriteStatus,
        };
        use crate::analysis_plan::SyntaxRestoreMask;
        use crate::cache::analysis_cache_adapter::{CacheAnalysisCache, SharedAnalysisCache};
        use crate::core::{
            Capabilities, Rule, RuleKind, RuleMeta, RuleOptions, RuleRuntimeViews,
            run_rules_observed,
        };
        use crate::diagnostics::{Diagnostic, Severity, TextRange};
        use crate::rule_manifest::FactViewRequirement;
        use crate::sdk::facts::{
            BranchObligations, ComplexityMetrics, FactView, FileMetrics, FunctionMetrics,
            Functions, GoTests, GoTypeDecls, Imports, JsxAttributes, Packages, StringLiterals,
            TsClasses, TsComponents,
        };
        use crate::snapshot_protocol::{
            HostRuleEntry, SnapshotFactSelection, SnapshotHeader, write_snapshot_to_writer,
        };

        fn json<T: serde::Serialize + ?Sized>(value: &T) -> String {
            serde_json::to_string(value).expect("serialize test value")
        }

        fn emit_summary(ctx: &mut crate::core::RuleCtx<'_>, label: &str, payload: String) {
            ctx.report(
                Diagnostic::info(
                    ctx.rule_id(),
                    "<workspace>",
                    TextRange::point(1, 1),
                    label.to_string(),
                )
                .with_evidence("payload", payload),
            );
        }

        fn make_rule<F>(
            id: &'static str,
            capabilities: Capabilities,
            views: &[(&'static str, &'static str)],
            run: F,
        ) -> (Rule, HostRuleEntry)
        where
            F: Fn(&AnalysisDb, &mut crate::core::RuleCtx<'_>) -> crate::rule_error::RuleResult
                + Send
                + Sync
                + 'static,
        {
            let requirements: Vec<FactViewRequirement> = views
                .iter()
                .map(|&(view_type, capability)| {
                    FactViewRequirement::generated(view_type, view_type, capability, "view")
                })
                .collect();
            let meta = RuleMeta {
                id: id.to_string(),
                description: id.to_string(),
                severity: Severity::Info,
                kind: RuleKind::Check,
            };
            let entry = HostRuleEntry::Rule {
                meta: meta.clone(),
                capabilities,
                fact_views: requirements.clone(),
            };
            let rule = Rule::from_parts_with_fact_views(
                move || meta.clone(),
                move || capabilities,
                requirements,
                run,
            );
            (rule, entry)
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join("go_pkg")).expect("go dir");
        std::fs::create_dir_all(repo.join("web")).expect("ts dir");
        std::fs::write(
            repo.join(".polint.toml"),
            "[workspace]\ninclude = [\"**/*.go\", \"**/*.ts\", \"**/*.tsx\"]\nexclude = []\n",
        )
        .expect("write config");

        for idx in 0..48 {
            std::fs::write(
                repo.join(format!("go_pkg/file_{idx:03}.go")),
                format!(
                    "package gopkg\n\nimport \"fmt\"\n\ntype Widget{idx} struct {{ Name string }}\n\nfunc Run{idx}(n int) error {{\n\tif n > 0 {{ fmt.Println(\"go-{idx}\") }}\n\treturn nil\n}}\n"
                ),
            )
            .expect("write go file");
            std::fs::write(
                repo.join(format!("web/comp_{idx:03}.tsx")),
                format!(
                    "import {{ dep }} from './dep-{idx}';\nexport class Box{idx} {{}}\nexport function Card{idx}() {{ return <div data-id=\"ts-{idx}\">{{dep}}</div>; }}\nexport function helper{idx}(n: number) {{ return n > 0 ? \"hi-{idx}\" : \"lo-{idx}\"; }}\n"
                ),
            )
            .expect("write tsx file");
        }
        std::fs::write(
            repo.join("go_pkg/file_000_test.go"),
            "package gopkg\n\nimport \"testing\"\n\nfunc TestRun000(t *testing.T) {\n\tt.Run(\"case\", func(t *testing.T) { if Run000(1) != nil { t.Fatal(\"err\") } })\n}\n",
        )
        .expect("write go test file");
        std::fs::write(
            repo.join("go_pkg/broken.go"),
            "package gopkg\nfunc broken( {\n",
        )
        .expect("write broken go");
        std::fs::write(repo.join("web/broken.ts"), "export function broken( {\n")
            .expect("write broken ts");

        let loaded = load_config(&repo).expect("load config");
        let empty_options = std::collections::BTreeMap::<String, RuleOptions>::new();

        let (rule_packages, entry_packages) = make_rule(
            "masked/packages",
            Capabilities::new().syntax(),
            &[("Packages", "syntax")],
            |db, ctx| {
                let view = Packages::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "packages", json(&first));
                Ok(())
            },
        );
        let (rule_functions, entry_functions) = make_rule(
            "masked/functions",
            Capabilities::new().syntax(),
            &[("Functions", "syntax")],
            |db, ctx| {
                let view = Functions::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "functions", json(&first));
                Ok(())
            },
        );
        let (rule_imports, entry_imports) = make_rule(
            "masked/imports",
            Capabilities::new().imports(),
            &[("Imports", "imports")],
            |db, ctx| {
                let view = Imports::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "imports", json(&first));
                Ok(())
            },
        );
        let (rule_branches, entry_branches) = make_rule(
            "masked/branches",
            Capabilities::new().branch_obligations(),
            &[("BranchObligations", "branch_obligations")],
            |db, ctx| {
                let view = BranchObligations::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "branches", json(&first));
                Ok(())
            },
        );
        let (rule_tests, entry_tests) = make_rule(
            "masked/go-tests",
            Capabilities::new().go_tests(),
            &[("GoTests", "go_tests")],
            |db, ctx| {
                let view = GoTests::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "tests", json(&first));
                Ok(())
            },
        );
        let (rule_go_types, entry_go_types) = make_rule(
            "masked/go-types",
            Capabilities::new().syntax(),
            &[("GoTypeDecls", "syntax")],
            |db, ctx| {
                let view = GoTypeDecls::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "go_types", json(&first));
                Ok(())
            },
        );
        let (rule_ts_components, entry_ts_components) = make_rule(
            "masked/ts-components",
            Capabilities::new().ts_components(),
            &[("TsComponents", "ts_components")],
            |db, ctx| {
                let view = TsComponents::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "ts_components", json(&first));
                Ok(())
            },
        );
        let (rule_ts_classes, entry_ts_classes) = make_rule(
            "masked/ts-classes",
            Capabilities::new().ts_classes(),
            &[("TsClasses", "ts_classes")],
            |db, ctx| {
                let view = TsClasses::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "ts_classes", json(&first));
                Ok(())
            },
        );
        let (rule_literals, entry_literals) = make_rule(
            "masked/literals",
            Capabilities::new().string_literals(),
            &[("StringLiterals", "string_literals")],
            |db, ctx| {
                let view = StringLiterals::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "literals", json(&first));
                Ok(())
            },
        );
        let (rule_jsx, entry_jsx) = make_rule(
            "masked/jsx",
            Capabilities::new().jsx_attributes(),
            &[("JsxAttributes", "jsx_attributes")],
            |db, ctx| {
                let view = JsxAttributes::build(db);
                let first: Vec<_> = view.iter().cloned().collect();
                let second: Vec<_> = view.iter().cloned().collect();
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "jsx", json(&first));
                Ok(())
            },
        );
        let (rule_metrics, entry_metrics) = make_rule(
            "masked/metrics",
            Capabilities::new()
                .file_metrics()
                .function_metrics()
                .complexity_metrics(),
            &[
                ("FileMetrics", "file_metrics"),
                ("FunctionMetrics", "function_metrics"),
                ("ComplexityMetrics", "complexity_metrics"),
            ],
            |db, ctx| {
                let fm = FileMetrics::build(db);
                let fnm = FunctionMetrics::build(db);
                let cm = ComplexityMetrics::build(db);
                let first = (
                    fm.iter().cloned().collect::<Vec<_>>(),
                    fnm.iter().cloned().collect::<Vec<_>>(),
                    cm.iter().cloned().collect::<Vec<_>>(),
                );
                let second = (
                    fm.iter().cloned().collect::<Vec<_>>(),
                    fnm.iter().cloned().collect::<Vec<_>>(),
                    cm.iter().cloned().collect::<Vec<_>>(),
                );
                assert_eq!(json(&first), json(&second));
                emit_summary(ctx, "metrics", json(&first));
                Ok(())
            },
        );
        let (rule_broad, entry_broad) = make_rule(
            "masked/broad",
            Capabilities::new()
                .syntax()
                .imports()
                .branch_obligations()
                .go_tests()
                .ts_components()
                .ts_classes()
                .string_literals()
                .jsx_attributes()
                .file_metrics()
                .function_metrics()
                .complexity_metrics(),
            &[
                ("Packages", "syntax"),
                ("Functions", "syntax"),
                ("Imports", "imports"),
                ("BranchObligations", "branch_obligations"),
                ("GoTests", "go_tests"),
                ("GoTypeDecls", "syntax"),
                ("TsComponents", "ts_components"),
                ("TsClasses", "ts_classes"),
                ("StringLiterals", "string_literals"),
                ("JsxAttributes", "jsx_attributes"),
                ("FileMetrics", "file_metrics"),
                ("FunctionMetrics", "function_metrics"),
                ("ComplexityMetrics", "complexity_metrics"),
            ],
            |db, ctx| {
                emit_summary(
                    ctx,
                    "broad",
                    json(&(
                        Packages::build(db).iter().count(),
                        Functions::build(db).iter().count(),
                        Imports::build(db).iter().count(),
                        BranchObligations::build(db).iter().count(),
                        GoTests::build(db).iter().count(),
                        GoTypeDecls::build(db).iter().count(),
                        TsComponents::build(db).iter().count(),
                        TsClasses::build(db).iter().count(),
                        StringLiterals::build(db).iter().count(),
                        JsxAttributes::build(db).iter().count(),
                        FileMetrics::build(db).iter().count(),
                        FunctionMetrics::build(db).iter().count(),
                        ComplexityMetrics::build(db).iter().count(),
                    )),
                );
                Ok(())
            },
        );

        let encode_thin_snapshot =
            |output: &KernelOutput, entry: &HostRuleEntry, rule_id: &str| -> Vec<u8> {
                let exact_enabled = std::collections::BTreeSet::from([rule_id.to_string()]);
                let entries = std::slice::from_ref(entry);
                let selection = SnapshotFactSelection::from_host_rules(
                    entries,
                    &exact_enabled,
                    &output.runtime_blocked_rules,
                );
                let header = SnapshotHeader {
                    jobs_threads: 1,
                    parallel: false,
                    kind: RuleKind::Check,
                    exact_enabled,
                    options: std::collections::BTreeMap::new(),
                    capability_support: output.capability_support.clone(),
                    completeness: output.completeness.clone(),
                    runtime_blocked_rules: output.runtime_blocked_rules.clone(),
                    unavailable_capabilities: output.db.unavailable_capabilities().clone(),
                    timings_nanos: None,
                    go_semantic_route_budget_steps: None,
                    has_source_text: selection.source_plan(&output.db).has_source_text,
                };
                let mut bytes = Vec::new();
                write_snapshot_to_writer(&mut bytes, &header, &output.db, selection)
                    .expect("encode thin snapshot");
                bytes
            };

        let run_embedded = |output: &KernelOutput, rule: &Rule, rule_id: &str| -> Vec<Diagnostic> {
            let exact_enabled = std::collections::BTreeSet::from([rule_id.to_string()]);
            let runtime = RuleRuntimeViews::new(
                &output.capability_support,
                &output.completeness,
                &output.runtime_blocked_rules,
            );
            let mut all_diags = output.diagnostics.clone();
            all_diags.extend(
                run_rules_observed(
                    &output.db,
                    std::slice::from_ref(rule),
                    &empty_options,
                    Some(&exact_enabled),
                    false,
                    &runtime,
                    None,
                )
                .diagnostics,
            );
            all_diags
        };

        // Sequence A (local layer cache): Narrow cold (masked) -> Broad warm (full hit).
        let local_narrow_first = Cache::new(temp.path().join("local-narrow-first"), true);
        let imports_plan =
            AnalysisPlan::from_rules(std::slice::from_ref(&rule_imports), None, &empty_options);
        let narrow_cold =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &local_narrow_first,
                config_digest: "cfg",
                rule_digest: "rules",
                plan: &imports_plan,
                parallel: true,
            })
            .expect("narrow cold masked run");
        assert_eq!(
            narrow_cold.db.syntax_restore_mask(),
            SyntaxRestoreMask::IMPORTS
        );
        assert!(!narrow_cold.db.imports().is_empty());
        assert!(narrow_cold.db.packages().is_empty());
        assert!(narrow_cold.db.functions().is_empty());
        assert!(narrow_cold.db.branches().is_empty());
        assert!(narrow_cold.db.tests().is_empty());
        assert!(narrow_cold.db.ts_components().is_empty());
        assert!(narrow_cold.db.ts_classes().is_empty());
        assert!(narrow_cold.db.string_literals().is_empty());
        assert!(narrow_cold.db.jsx_attributes().is_empty());
        assert!(narrow_cold.db.go_types().is_empty());

        let broad_plan =
            AnalysisPlan::from_rules(std::slice::from_ref(&rule_broad), None, &empty_options);
        let broad_after_narrow =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &local_narrow_first,
                config_digest: "cfg",
                rule_digest: "rules",
                plan: &broad_plan,
                parallel: true,
            })
            .expect("broad warm run after narrow cold");
        let go_hits = broad_after_narrow
            .run_report
            .provider_telemetry
            .iter()
            .find(|t| t.provider_id == "polint.go.syntax")
            .unwrap()
            .cache_stats
            .hits;
        let ts_hits = broad_after_narrow
            .run_report
            .provider_telemetry
            .iter()
            .find(|t| t.provider_id == "polint.ts.syntax")
            .unwrap()
            .cache_stats
            .hits;
        assert!(
            go_hits > 0 && ts_hits > 0,
            "broad run must hit shards cached by narrow cold run"
        );

        // Sequence B (local layer cache): Broad cold -> Narrow warm across every narrow view,
        // verifying:
        //   1. Excluded stores actually have 0 rows (genuinely masked) while requested stores are non-empty.
        //   2. Real embedded rule execution matches unmasked full restore byte-for-byte.
        //   3. Real thin-SDK PLSN snapshot bytes match unmasked full restore byte-for-byte.
        //   4. Active-rule coverage check passes for derived masks and rejects missing required/join bits.
        let local_broad_first = Cache::new(temp.path().join("local-broad-first"), true);
        let full_ref_cache = Cache::new(temp.path().join("local-full-ref"), true);
        let broad_cold =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &local_broad_first,
                config_digest: "cfg",
                rule_digest: "rules",
                plan: &broad_plan,
                parallel: true,
            })
            .expect("broad cold run");
        assert_eq!(
            json(&run_embedded(
                &broad_after_narrow,
                &rule_broad,
                "masked/broad"
            )),
            json(&run_embedded(&broad_cold, &rule_broad, "masked/broad")),
        );
        assert_eq!(
            encode_thin_snapshot(&broad_after_narrow, &entry_broad, "masked/broad"),
            encode_thin_snapshot(&broad_cold, &entry_broad, "masked/broad"),
        );

        let narrow_cases: Vec<(&str, &Rule, &HostRuleEntry, SyntaxRestoreMask)> = vec![
            (
                "masked/packages",
                &rule_packages,
                &entry_packages,
                SyntaxRestoreMask::PACKAGES,
            ),
            (
                "masked/functions",
                &rule_functions,
                &entry_functions,
                SyntaxRestoreMask::FUNCTIONS,
            ),
            (
                "masked/imports",
                &rule_imports,
                &entry_imports,
                SyntaxRestoreMask::IMPORTS,
            ),
            (
                "masked/branches",
                &rule_branches,
                &entry_branches,
                SyntaxRestoreMask::BRANCHES.with_required_joins(),
            ),
            (
                "masked/go-tests",
                &rule_tests,
                &entry_tests,
                SyntaxRestoreMask::TESTS.with_required_joins(),
            ),
            (
                "masked/go-types",
                &rule_go_types,
                &entry_go_types,
                SyntaxRestoreMask::GO_TYPES,
            ),
            (
                "masked/ts-components",
                &rule_ts_components,
                &entry_ts_components,
                SyntaxRestoreMask::TS_COMPONENTS.with_required_joins(),
            ),
            (
                "masked/ts-classes",
                &rule_ts_classes,
                &entry_ts_classes,
                SyntaxRestoreMask::TS_CLASSES,
            ),
            (
                "masked/literals",
                &rule_literals,
                &entry_literals,
                SyntaxRestoreMask::STRING_LITERALS,
            ),
            (
                "masked/jsx",
                &rule_jsx,
                &entry_jsx,
                SyntaxRestoreMask::JSX_ATTRIBUTES,
            ),
            (
                "masked/metrics",
                &rule_metrics,
                &entry_metrics,
                SyntaxRestoreMask::FUNCTIONS,
            ),
        ];

        for (rule_id, rule, entry, expected_mask) in &narrow_cases {
            let plan = AnalysisPlan::from_rules(std::slice::from_ref(rule), None, &empty_options);
            assert!(plan.syntax_restore_mask_covers_active_rules(*expected_mask));
            assert!(
                !plan.syntax_restore_mask_covers_active_rules(SyntaxRestoreMask::EMPTY),
                "{rule_id}: empty mask must fail active-rule coverage check"
            );

            // Genuinely masked warm run (skip_validation_for_test = true).
            let masked =
                AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                    loaded: &loaded,
                    cache: &local_broad_first,
                    config_digest: "cfg",
                    rule_digest: "rules",
                    plan: &plan,
                    parallel: true,
                })
                .expect("masked narrow run");
            assert_eq!(masked.db.syntax_restore_mask(), *expected_mask);
            assert!(!masked.db.syntax_restore_mask().is_all());

            // Assert exact store emptiness/population matches expected_mask.
            assert_eq!(!masked.db.packages().is_empty(), expected_mask.packages());
            assert_eq!(!masked.db.functions().is_empty(), expected_mask.functions());
            assert_eq!(!masked.db.imports().is_empty(), expected_mask.imports());
            assert_eq!(!masked.db.branches().is_empty(), expected_mask.branches());
            assert_eq!(!masked.db.tests().is_empty(), expected_mask.tests());
            assert_eq!(
                !masked.db.ts_components().is_empty(),
                expected_mask.ts_components()
            );
            assert_eq!(
                !masked.db.ts_classes().is_empty(),
                expected_mask.ts_classes()
            );
            assert_eq!(
                !masked.db.string_literals().is_empty(),
                expected_mask.string_literals()
            );
            assert_eq!(
                !masked.db.jsx_attributes().is_empty(),
                expected_mask.jsx_attributes()
            );
            assert_eq!(!masked.db.go_types().is_empty(), expected_mask.go_types());

            // Full unmasked reference run (forced validation -> SyntaxRestoreMask::ALL
            // regardless of debug or release build configuration).
            let full = AnalysisKernel::run_for_rule_check_with_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &full_ref_cache,
                config_digest: "cfg",
                rule_digest: "rules",
                plan: &plan,
                parallel: true,
            })
            .expect("full reference run");
            assert_eq!(full.db.syntax_restore_mask(), SyntaxRestoreMask::ALL);

            // 1. Embedded host rule execution parity (including parser diagnostics, IDs, joins).
            let masked_embedded = run_embedded(&masked, rule, rule_id);
            let full_embedded = run_embedded(&full, rule, rule_id);
            assert_eq!(
                json(&masked_embedded),
                json(&full_embedded),
                "{rule_id}: masked embedded rule diagnostics must match full restore"
            );

            // 2. Thin host PLSN wire snapshot byte-for-byte parity.
            let masked_snapshot = encode_thin_snapshot(&masked, entry, rule_id);
            let full_snapshot = encode_thin_snapshot(&full, entry, rule_id);
            assert_eq!(
                masked_snapshot, full_snapshot,
                "{rule_id}: masked thin-SDK PLSN snapshot bytes must match full restore"
            );
        }

        // Verify join-bit omission is rejected by the active-rule coverage check.
        for (rule, raw_unjoined_bit) in [
            (&rule_tests, SyntaxRestoreMask::TESTS),
            (&rule_branches, SyntaxRestoreMask::BRANCHES),
            (&rule_ts_components, SyntaxRestoreMask::TS_COMPONENTS),
        ] {
            let plan = AnalysisPlan::from_rules(std::slice::from_ref(rule), None, &empty_options);
            assert!(!plan.syntax_restore_mask_covers_active_rules(raw_unjoined_bit));
        }

        // Part B: Shared syntax cache mode (`shares_syntax() == true`) through real Go and TS
        // sharded syntax drivers backed by real on-disk layer+file cache (CI-safe on all OSes).
        struct SharedSyntaxModeLayerBatch<'a> {
            inner: Box<dyn LayerCacheBatch + 'a>,
            cache: &'a CacheAnalysisCache,
        }

        impl LayerCacheBatch for SharedSyntaxModeLayerBatch<'_> {
            fn read_layer_json(
                &self,
                key: &LayerCacheKeyParts,
                validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
            ) -> LayerCacheReadOutcome {
                self.inner.read_layer_json(key, validate)
            }

            fn write_layer_json(
                &self,
                key: &LayerCacheKeyParts,
                output_digest: &Digest,
                _payload_digest: &Digest,
                precision: LayerCachePrecision,
                validation: &str,
                payload_json: &[u8],
            ) -> Result<LayerCacheWriteStatus, String> {
                if precision != LayerCachePrecision::Syntax || validation != "native_trusted" {
                    return Ok(LayerCacheWriteStatus::BypassedDisabled);
                }
                let checksum = self.cache.payload_digest_for_json_bytes(payload_json)?;
                self.inner.write_layer_json(
                    key,
                    output_digest,
                    &checksum,
                    precision,
                    validation,
                    payload_json,
                )
            }
        }

        struct SharedSyntaxModeCache {
            inner: SharedAnalysisCache,
        }

        impl AnalysisCache for SharedSyntaxModeCache {
            fn is_enabled(&self) -> bool {
                self.inner.is_enabled()
            }

            fn shares_syntax(&self) -> bool {
                true
            }

            fn read_file_json(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome {
                self.inner.read_file_json(key)
            }

            fn write_file_json(
                &self,
                key: &FileCacheKeyParts,
                payload_json: &[u8],
            ) -> Result<(), String> {
                self.inner.write_file_json(key, payload_json)
            }

            fn open_file_cache_batch(&self) -> Box<dyn FileCacheBatch + '_> {
                self.inner.open_file_cache_batch()
            }

            fn open_layer_cache_batch(&self) -> Box<dyn LayerCacheBatch + '_> {
                Box::new(SharedSyntaxModeLayerBatch {
                    inner: self.inner.open_layer_cache_batch(),
                    cache: self.inner.as_ref(),
                })
            }

            fn payload_digest_for_json_bytes(&self, payload_json: &[u8]) -> Result<Digest, String> {
                self.inner.payload_digest_for_json_bytes(payload_json)
            }
        }

        let shared_mode_cache = SharedSyntaxModeCache {
            inner: CacheAnalysisCache::local_only(Cache::new(
                temp.path().join("shared-mode-disk-cache"),
                true,
            )),
        };
        assert!(shared_mode_cache.shares_syntax());

        let load_fresh_db = || {
            let mut db = crate::fs::load_analysis_files(&loaded).expect("load source files");
            db.defer_syntax_fact_metadata();
            db
        };

        let run_both_frontends = |mask: SyntaxRestoreMask| {
            let mut db = load_fresh_db();
            db.set_syntax_restore_mask(mask);
            let go_files: Vec<_> = db
                .files()
                .iter()
                .filter(|f| f.language == crate::core::Language::Go)
                .cloned()
                .collect();
            let go_refs: Vec<&_> = go_files.iter().collect();
            let ts_files: Vec<_> = db
                .files()
                .iter()
                .filter(|f| {
                    matches!(
                        f.language,
                        crate::core::Language::TypeScript
                            | crate::core::Language::Tsx
                            | crate::core::Language::JavaScript
                            | crate::core::Language::Jsx
                    )
                })
                .cloned()
                .collect();
            let ts_refs: Vec<&_> = ts_files.iter().collect();
            let go_res = crate::go::analyze_files_with_plan_options_and_cache_stats(
                &mut db,
                &go_refs,
                &shared_mode_cache,
                "cfg",
                "rules",
                "plan",
                true,
            );
            let ts_res = crate::ts::analyze_files_with_plan_options_and_cache_stats(
                &mut db,
                &ts_refs,
                &shared_mode_cache,
                "cfg",
                "rules",
                "plan",
                true,
            );
            (db, go_res, ts_res)
        };

        // Shared-mode narrow cold (IMPORTS) writes complete portable shards -> broad warm hits 100%.
        let (shared_narrow_cold, go_cold, ts_cold) = run_both_frontends(SyntaxRestoreMask::IMPORTS);
        assert_eq!(go_cold.cache_stats.hits, 0);
        assert!(go_cold.cache_stats.writes > 0);
        assert_eq!(ts_cold.cache_stats.hits, 0);
        assert!(ts_cold.cache_stats.writes > 0);
        assert!(!shared_narrow_cold.imports().is_empty());
        assert!(shared_narrow_cold.functions().is_empty());
        assert!(shared_narrow_cold.string_literals().is_empty());

        let (shared_broad_warm, go_broad, ts_broad) = run_both_frontends(SyntaxRestoreMask::ALL);
        assert!(go_broad.cache_stats.hits > 0 && go_broad.cache_stats.misses == 0);
        assert!(ts_broad.cache_stats.hits > 0 && ts_broad.cache_stats.misses == 0);
        assert_eq!(go_broad.output_digest, go_cold.output_digest);
        assert_eq!(ts_broad.output_digest, ts_cold.output_digest);
        assert_eq!(
            json(shared_broad_warm.imports()),
            json(shared_narrow_cold.imports())
        );
        assert_eq!(
            json(&go_broad.diagnostics),
            json(&go_cold.diagnostics),
            "shared-mode Go parser diagnostics must match between narrow cold and broad warm"
        );
        assert_eq!(
            json(&ts_broad.diagnostics),
            json(&ts_cold.diagnostics),
            "shared-mode TS parser diagnostics must match between narrow cold and broad warm"
        );

        // Shared-mode broad-warm -> disjoint narrow warm (TS_COMPONENTS | TESTS) hits 100% and preserves joins.
        let (shared_disjoint_warm, go_disjoint, ts_disjoint) =
            run_both_frontends(SyntaxRestoreMask::TESTS.union(SyntaxRestoreMask::TS_COMPONENTS));
        assert!(go_disjoint.cache_stats.hits > 0 && go_disjoint.cache_stats.misses == 0);
        assert!(ts_disjoint.cache_stats.hits > 0 && ts_disjoint.cache_stats.misses == 0);
        assert_eq!(go_disjoint.output_digest, go_broad.output_digest);
        assert_eq!(ts_disjoint.output_digest, ts_broad.output_digest);
        assert!(shared_disjoint_warm.imports().is_empty());
        assert!(shared_disjoint_warm.string_literals().is_empty());
        assert_eq!(
            json(shared_disjoint_warm.tests()),
            json(shared_broad_warm.tests())
        );
        assert_eq!(
            json(shared_disjoint_warm.ts_components()),
            json(shared_broad_warm.ts_components())
        );
        assert_eq!(
            json(shared_disjoint_warm.functions()),
            json(shared_broad_warm.functions())
        );
    }

    #[test]
    fn syntax_restore_mask_covers_enabled_providers_rejects_insufficient_masks() {
        use crate::analysis_plan::SyntaxRestoreMask;

        let all_except_functions = SyntaxRestoreMask::PACKAGES
            .union(SyntaxRestoreMask::IMPORTS)
            .union(SyntaxRestoreMask::BRANCHES)
            .union(SyntaxRestoreMask::TESTS)
            .union(SyntaxRestoreMask::COVERAGE)
            .union(SyntaxRestoreMask::TS_COMPONENTS)
            .union(SyntaxRestoreMask::TS_CLASSES)
            .union(SyntaxRestoreMask::STRING_LITERALS)
            .union(SyntaxRestoreMask::JSX_ATTRIBUTES)
            .union(SyntaxRestoreMask::GO_TYPES);
        assert!(!all_except_functions.is_all());
        assert!(!all_except_functions.functions());

        // Shallow providers without syntax inputs accept narrow masks.
        let shallow_syntax_only =
            BTreeSet::from(["polint.source", "polint.go.syntax", "polint.ts.syntax"]);
        assert!(
            AnalysisKernel::syntax_restore_mask_covers_enabled_providers(
                SyntaxRestoreMask::EMPTY,
                &shallow_syntax_only
            )
        );
        assert!(
            AnalysisKernel::syntax_restore_mask_covers_enabled_providers(
                SyntaxRestoreMask::IMPORTS,
                &shallow_syntax_only
            )
        );

        // Metrics declares `"functions"` as an input, so any mask missing
        // `FUNCTIONS` must fail the enabled-provider coverage guard.
        let with_metrics = BTreeSet::from([
            "polint.source",
            "polint.go.syntax",
            "polint.ts.syntax",
            "polint.metrics",
        ]);
        for insufficient in [
            SyntaxRestoreMask::EMPTY,
            SyntaxRestoreMask::IMPORTS,
            all_except_functions,
        ] {
            assert!(
                !AnalysisKernel::syntax_restore_mask_covers_enabled_providers(
                    insufficient,
                    &with_metrics
                ),
                "polint.metrics must reject mask without FUNCTIONS"
            );
        }
        assert!(
            AnalysisKernel::syntax_restore_mask_covers_enabled_providers(
                SyntaxRestoreMask::FUNCTIONS,
                &with_metrics
            )
        );
        assert!(
            AnalysisKernel::syntax_restore_mask_covers_enabled_providers(
                SyntaxRestoreMask::ALL,
                &with_metrics
            )
        );

        // Any non-shallow provider requires `SyntaxRestoreMask::ALL` and must
        // reject every narrow mask.
        for non_shallow in ["polint.module_graph", "polint.symbol_graph", "polint.calls"] {
            let enabled = BTreeSet::from(["polint.source", "polint.go.syntax", non_shallow]);
            for narrow in [
                SyntaxRestoreMask::EMPTY,
                SyntaxRestoreMask::IMPORTS,
                SyntaxRestoreMask::FUNCTIONS,
                all_except_functions,
            ] {
                assert!(
                    !AnalysisKernel::syntax_restore_mask_covers_enabled_providers(narrow, &enabled),
                    "{non_shallow} must reject narrow syntax restore mask"
                );
            }
            assert!(
                AnalysisKernel::syntax_restore_mask_covers_enabled_providers(
                    SyntaxRestoreMask::ALL,
                    &enabled
                )
            );
        }
    }

    #[cfg(not(feature = "lang-go"))]
    #[test]
    fn disabled_go_frontend_emits_diagnostic_and_blocks_packages_without_blocking_source_sibling() {
        let temp = tempfile::tempdir().expect("temp directory");
        std::fs::write(
            temp.path().join(".polint.toml"),
            "[workspace]\ninclude = [\"**/*.go\"]\nexclude = []\n",
        )
        .expect("write config");
        std::fs::write(
            temp.path().join("main.go"),
            "package main\nfunc main() {}\n",
        )
        .expect("write go file");
        let loaded = load_config(temp.path()).expect("config loads");
        let cache = Cache::default_for_repo(temp.path(), false);

        let source_rule = rule_with_views(
            "local/source-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("SourceFiles", "syntax")],
        );
        let packages_rule = rule_with_views(
            "local/packages-only",
            crate::core::RuleKind::Check,
            crate::core::Capabilities::new().syntax(),
            &[("Packages", "syntax")],
        );

        let source_plan = AnalysisPlan::from_rules(
            std::slice::from_ref(&source_rule),
            None,
            &std::collections::BTreeMap::new(),
        );
        let source_only =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &source_plan,
                parallel: false,
            })
            .expect("source-only check runs");
        assert!(
            !source_only
                .diagnostics
                .iter()
                .any(|diag| diag.rule_id == "polint/capability"),
            "source-only check does not invoke disabled Go frontend"
        );
        assert!(source_only.runtime_blocked_rules.is_empty());

        let combined_plan = AnalysisPlan::from_rules(
            &[source_rule, packages_rule],
            None,
            &std::collections::BTreeMap::new(),
        );
        let combined =
            AnalysisKernel::run_for_rule_check_without_validation_for_test(KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "config",
                rule_digest: "rules",
                plan: &combined_plan,
                parallel: false,
            })
            .expect("combined check runs");
        assert!(
            combined.diagnostics.iter().any(|diag| {
                diag.rule_id == "polint/capability"
                    && diag.evidence.iter().any(|item| {
                        item.label == "reason" && item.value == "language-feature-disabled"
                    })
            }),
            "disabled Go frontend must retain language-feature-disabled diagnostic"
        );
        assert!(
            combined
                .runtime_blocked_rules
                .contains("local/packages-only")
        );
        assert!(!combined.runtime_blocked_rules.contains("local/source-only"));
        assert!(
            combined
                .completeness
                .for_rule("local/source-only")
                .is_complete()
        );
        assert!(
            !combined
                .completeness
                .for_rule("local/packages-only")
                .is_complete()
        );
    }

    #[test]
    fn review_kernel_uses_changed_only_loader_only_when_plan_and_guards_allow() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).expect("src dir");
        std::fs::write(temp.path().join("src/a.go"), "package a\n").expect("write a");
        std::fs::write(temp.path().join("src/b.go"), "package b\n").expect("write b");
        std::fs::write(temp.path().join("src/c.go"), "package c\n").expect("write c");

        let loaded = load_config(temp.path()).expect("load config");
        let cache = Cache::default_for_repo(temp.path(), false);

        let changed_rule = crate::core::Rule::from_parts_with_fact_views(
            || crate::core::RuleMeta {
                id: "review/changed".to_string(),
                description: "ChangedFiles only".to_string(),
                severity: crate::diagnostics::Severity::Warn,
                kind: crate::core::RuleKind::Review,
            },
            || crate::core::Capabilities::new().changeset(),
            vec![crate::rule_manifest::FactViewRequirement::generated(
                "ChangedFiles",
                "polint::sdk::facts::ChangedFiles<'_>",
                "changeset",
                "changes",
            )],
            |_db, _ctx| Ok(()),
        );
        let source_rule = crate::core::Rule::from_parts_with_fact_views(
            || crate::core::RuleMeta {
                id: "review/source".to_string(),
                description: "SourceFiles".to_string(),
                severity: crate::diagnostics::Severity::Warn,
                kind: crate::core::RuleKind::Review,
            },
            || crate::core::Capabilities::new().syntax(),
            vec![crate::rule_manifest::FactViewRequirement::generated(
                "SourceFiles",
                "polint::sdk::facts::SourceFiles<'_>",
                "syntax",
                "files",
            )],
            |_db, _ctx| Ok(()),
        );
        let changed_plan =
            AnalysisPlan::from_rules(std::slice::from_ref(&changed_rule), None, &BTreeMap::new());
        let mixed_plan =
            AnalysisPlan::from_rules(&[changed_rule, source_rule.clone()], None, &BTreeMap::new());
        let source_plan = AnalysisPlan::from_rules(&[source_rule], None, &BTreeMap::new());

        let snapshot_counts = || {
            (
                CHANGED_ONLY_LOAD_CALLS.with(std::cell::Cell::get),
                FULL_DISCOVERY_LOAD_CALLS.with(std::cell::Cell::get),
                CHANGED_ONLY_SOURCE_READS.with(std::cell::Cell::get),
            )
        };

        // 1. Eligible ChangedFiles-only plan with empty diff: zero walk, zero source reads.
        let empty_cs = crate::core::ReviewChangeset::default();
        let before = snapshot_counts();
        let out = AnalysisKernel::run_for_review(
            KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "cfg",
                rule_digest: "r1",
                plan: &changed_plan,
                parallel: false,
            },
            Some(&empty_cs),
        )
        .expect("changed-only empty diff");
        let after = snapshot_counts();
        assert_eq!(after.0 - before.0, 1);
        assert_eq!(after.1 - before.1, 0);
        assert_eq!(after.2 - before.2, 0);
        assert!(out.db.files().is_empty());

        // 2. Ineligible SourceFiles plan with empty diff MUST still run full discovery.
        let before = snapshot_counts();
        let out = AnalysisKernel::run_for_review(
            KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "cfg",
                rule_digest: "r2",
                plan: &source_plan,
                parallel: false,
            },
            Some(&empty_cs),
        )
        .expect("source-files empty diff");
        let after = snapshot_counts();
        assert_eq!(after.0 - before.0, 0);
        assert_eq!(after.1 - before.1, 1);
        assert_eq!(out.db.files().len(), 3);

        // 3. Eligible ChangedFiles-only plan with 1 changed file reads only that 1 file.
        let one_cs = crate::core::ReviewChangeset {
            files: vec![crate::core::ChangedFile {
                path: "src/b.go".to_string(),
                status: crate::core::ChangeStatus::Modified,
                new_line_ranges: vec![(1, 1)],
            }],
        };
        let before = snapshot_counts();
        let out = AnalysisKernel::run_for_review(
            KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "cfg",
                rule_digest: "r3",
                plan: &changed_plan,
                parallel: false,
            },
            Some(&one_cs),
        )
        .expect("changed-only one file");
        let after = snapshot_counts();
        assert_eq!(after.0 - before.0, 1);
        assert_eq!(after.1 - before.1, 0);
        assert_eq!(after.2 - before.2, 1);
        assert_eq!(out.db.files().len(), 1);
        assert_eq!(out.db.files()[0].relative_path, "src/b.go");

        // 4. Mixed plan (ChangedFiles + SourceFiles) MUST run full discovery.
        let before = snapshot_counts();
        let out = AnalysisKernel::run_for_review(
            KernelInput {
                loaded: &loaded,
                cache: &cache,
                config_digest: "cfg",
                rule_digest: "r4",
                plan: &mixed_plan,
                parallel: false,
            },
            Some(&one_cs),
        )
        .expect("mixed plan");
        let after = snapshot_counts();
        assert_eq!(after.0 - before.0, 0);
        assert_eq!(after.1 - before.1, 1);
        assert_eq!(out.db.files().len(), 3);

        // 5. Configured `[path_contexts]` MUST fall back to full discovery.
        let mut with_path_contexts = loaded;
        with_path_contexts
            .config
            .path_contexts
            .pairs
            .push(crate::config::PathContextPair {
                name: "pair".to_string(),
                left_before_ctx: "src/".to_string(),
                left_after_ctx: ".go".to_string(),
                right_before_ctx: "src/".to_string(),
                right_after_ctx: ".go".to_string(),
            });
        let before = snapshot_counts();
        let out = AnalysisKernel::run_for_review(
            KernelInput {
                loaded: &with_path_contexts,
                cache: &cache,
                config_digest: "cfg",
                rule_digest: "r5",
                plan: &changed_plan,
                parallel: false,
            },
            Some(&one_cs),
        )
        .expect("path contexts fallback");
        let after = snapshot_counts();
        assert_eq!(after.0 - before.0, 0);
        assert_eq!(after.1 - before.1, 1);
        assert_eq!(out.db.files().len(), 3);
    }
}
