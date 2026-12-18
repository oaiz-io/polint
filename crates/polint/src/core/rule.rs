//! Rule registration, options, context, and execution.
//!
//! Extracted from the core monolith without behaviour changes.

use super::AnalysisDb;
use super::capability::{Capabilities, CapabilitySupportStatus, CapabilitySupportView};
use super::completeness::CompletenessView;
use super::ids::FileId;
use super::span::Span;
use crate::diagnostics::{Diagnostic, Severity, TextRange as DiagnosticRange, dedupe_diagnostics};
use crate::rule_error::RuleResult;
use crate::rule_manifest::FactViewRequirement;
#[cfg(any(feature = "engine", test))]
use crate::rule_manifest::RuleManifest;
use crate::sdk::scope::CompiledRuleScope;
#[cfg(feature = "engine")]
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(feature = "engine")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Arbitrary per-rule configuration value from `.polint.toml`.
///
/// Rules read these through [`RuleOptions::settings`] when the built-in shortcut
/// fields (`max`, `deny`, `forbidden_imports`, etc.) are not expressive enough.
pub type RuleConfigValue = toml::Value;

/// Whether a rule runs under `polint check` (`Check`) or `polint review` (`Review`).
///
/// Authored via `#[polint::rule(..., kind = "check" | "review")]`. Defaults to
/// `Check`, so every existing rule keeps its behavior. `polint check` executes
/// only `Check` rules; `polint review` executes only `Review` rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    /// A normal rule that runs under `polint check`.
    #[default]
    Check,
    /// A diff-gated rule that runs under `polint review`.
    Review,
}

/// Static metadata for a rule as shown in diagnostics, config, and registries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleMeta {
    pub id: String,
    pub description: String,
    pub severity: Severity,
    /// Which command runs this rule (`check` vs `review`); defaults to `check`.
    #[serde(default)]
    pub kind: RuleKind,
}

pub(crate) type RuleMetaFn = dyn Fn() -> RuleMeta + Send + Sync;
pub(crate) type RuleCapabilitiesFn = dyn Fn() -> Capabilities + Send + Sync;
pub(crate) type RuleRunFn = dyn Fn(&AnalysisDb, &mut RuleCtx<'_>) -> RuleResult + Send + Sync;

/// Opaque static-analysis rule registered with the runner.
///
/// Rule authors create this through `#[polint::rule]`. The value is intentionally
/// not a trait: repo-local rules must be written in the analyzable macro shape so
/// capabilities come from typed fact-view parameters.
#[derive(Clone)]
#[non_exhaustive]
pub struct Rule {
    meta: Arc<RuleMetaFn>,
    capabilities: Arc<RuleCapabilitiesFn>,
    fact_views: Arc<[FactViewRequirement]>,
    run: Arc<RuleRunFn>,
}

impl Rule {
    pub(crate) fn from_erased_parts(
        meta: Arc<RuleMetaFn>,
        capabilities: Arc<RuleCapabilitiesFn>,
        fact_views: Arc<[FactViewRequirement]>,
        run: Arc<RuleRunFn>,
    ) -> Self {
        Self {
            meta,
            capabilities,
            fact_views,
            run,
        }
    }

    #[cfg(all(test, feature = "engine"))]
    pub(crate) fn from_parts<M, C, R>(meta: M, capabilities: C, run: R) -> Self
    where
        M: Fn() -> RuleMeta + Send + Sync + 'static,
        C: Fn() -> Capabilities + Send + Sync + 'static,
        R: Fn(&AnalysisDb, &mut RuleCtx<'_>) -> RuleResult + Send + Sync + 'static,
    {
        Self::from_erased_parts(
            Arc::new(meta),
            Arc::new(capabilities),
            Arc::from([]),
            Arc::new(run),
        )
    }

    #[cfg(all(test, feature = "engine"))]
    pub(crate) fn from_parts_with_fact_views<M, C, R>(
        meta: M,
        capabilities: C,
        fact_views: Vec<FactViewRequirement>,
        run: R,
    ) -> Self
    where
        M: Fn() -> RuleMeta + Send + Sync + 'static,
        C: Fn() -> Capabilities + Send + Sync + 'static,
        R: Fn(&AnalysisDb, &mut RuleCtx<'_>) -> RuleResult + Send + Sync + 'static,
    {
        Self::from_erased_parts(
            Arc::new(meta),
            Arc::new(capabilities),
            Arc::from(fact_views.into_boxed_slice()),
            Arc::new(run),
        )
    }

    pub(crate) fn meta(&self) -> RuleMeta {
        (self.meta)()
    }

    pub(crate) fn capabilities(&self) -> Capabilities {
        (self.capabilities)()
    }

    #[cfg(any(feature = "engine", test))]
    pub(crate) fn manifest(&self, options: Option<&RuleOptions>) -> RuleManifest {
        RuleManifest::from_parts(
            self.meta(),
            self.capabilities(),
            self.fact_views.iter().cloned().collect(),
            options,
        )
    }

    pub(crate) fn run(&self, db: &AnalysisDb, ctx: &mut RuleCtx<'_>) -> RuleResult {
        (self.run)(db, ctx)
    }

    pub(crate) fn fact_views(&self) -> &[FactViewRequirement] {
        &self.fact_views
    }
}

thread_local! {
    /// Operations policy queries on this thread have examined.
    ///
    /// Rules run one at a time per worker, so a thread-local counter
    /// attributes observations to the rule that made them without threading a
    /// counter through every fact view. The runner resets it before each rule
    /// and reads it after.
    static OBSERVED_EVENTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(crate) fn observe_events(count: u64) {
    OBSERVED_EVENTS.with(|observed| observed.set(observed.get().saturating_add(count)));
}

pub(crate) fn take_observed_events() -> u64 {
    OBSERVED_EVENTS.with(|observed| observed.replace(0))
}

/// Resolved per-rule options from configuration.
///
/// Built-in and repo-local rules can read these values through
/// [`RuleCtx::options`] to apply severity overrides, file filters, thresholds,
/// denied values, or import-boundary settings.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct RuleOptions {
    /// Severity override from config, if any.
    pub severity: Option<Severity>,
    /// File include globs for this rule.
    pub files: Vec<String>,
    /// File globs to skip for this rule.
    pub allow_files: Vec<String>,
    /// Rule-defined allow list. Helpers treat this as exact file paths only when documented.
    pub allow: Vec<String>,
    /// Common numeric threshold used by example complexity/test-size rules.
    pub max: Option<u32>,
    /// Common deny list used by literal/pattern rules.
    pub deny: Vec<String>,
    /// Common import-boundary map: source glob -> forbidden import patterns.
    pub forbidden_imports: BTreeMap<String, Vec<String>>,
    /// Arbitrary extra fields from this rule's `[[rules.config]]` table.
    pub settings: BTreeMap<String, RuleConfigValue>,
}

/// Borrowed execution context passed to a single rule run.
///
/// The context owns reporting, options, path lookup, and support metadata.
/// Analysis facts are exposed through typed SDK fact views requested in a
/// `#[polint::rule]` function signature.
#[non_exhaustive]
pub struct RuleCtx<'a> {
    db: &'a AnalysisDb,
    diagnostics: Vec<Diagnostic>,
    rule: RuleMeta,
    options: RuleOptions,
    compiled_scope: OnceLock<CompiledRuleScope>,
    capability_support: CapabilitySupportView,
    completeness: CompletenessView,
}

impl<'a> RuleCtx<'a> {
    /// Creates a rule context for one rule execution.
    #[cfg(test)]
    pub(crate) fn new(db: &'a AnalysisDb, rule: RuleMeta, options: RuleOptions) -> Self {
        Self::with_capability_support(db, rule, options, CapabilitySupportView::empty())
    }

    #[cfg(test)]
    pub(crate) fn with_capability_support(
        db: &'a AnalysisDb,
        rule: RuleMeta,
        options: RuleOptions,
        capability_support: CapabilitySupportView,
    ) -> Self {
        Self::with_runtime_views(
            db,
            rule,
            options,
            capability_support,
            CompletenessView::unknown(),
        )
    }

    pub(crate) fn with_runtime_views(
        db: &'a AnalysisDb,
        rule: RuleMeta,
        options: RuleOptions,
        capability_support: CapabilitySupportView,
        completeness: CompletenessView,
    ) -> Self {
        Self {
            db,
            diagnostics: Vec::new(),
            rule,
            options,
            compiled_scope: OnceLock::new(),
            capability_support,
            completeness,
        }
    }

    fn compiled_scope(&self) -> &CompiledRuleScope {
        self.compiled_scope
            .get_or_init(|| CompiledRuleScope::from_options(&self.options))
    }

    /// Returns resolved options for the current rule.
    pub fn options(&self) -> &RuleOptions {
        &self.options
    }

    /// Returns `true` when `path` is within this rule's path scope (`files`,
    /// `allow_files`, and exact-path `allow`).
    ///
    /// Equivalent to [`crate::sdk::scope::file_in_scope`] evaluated against
    /// [`Self::options`], reusing a lazily compiled matcher across repeated
    /// checks in the same rule run.
    #[must_use]
    pub fn path_in_scope(&self, path: &str) -> bool {
        self.compiled_scope().in_scope(path)
    }

    /// Returns `true` when `path` matches this rule's `files` and `allow_files`
    /// globs without consulting `options.allow`.
    ///
    /// Equivalent to [`crate::sdk::scope::file_matches_globs`] evaluated
    /// against [`Self::options`], reusing a lazily compiled matcher across
    /// repeated checks in the same rule run.
    #[must_use]
    pub fn path_matches_globs(&self, path: &str) -> bool {
        self.compiled_scope().matches_globs(path)
    }

    /// Returns `true` when the display path of `file` is within this rule's
    /// path scope (`files`, `allow_files`, and exact-path `allow`).
    ///
    /// Equivalent to calling [`crate::sdk::scope::file_in_scope`] with
    /// [`Self::options`] and [`Self::file_path`], without allocating a path
    /// string on every call.
    #[must_use]
    pub fn file_in_scope(&self, file: FileId) -> bool {
        let path = self
            .db
            .file(file)
            .map(|source| source.relative_path.as_str())
            .unwrap_or("<unknown>");
        self.compiled_scope().in_scope(path)
    }

    /// Returns `true` when the display path of `file` matches this rule's
    /// `files` and `allow_files` globs without consulting `options.allow`.
    ///
    /// Equivalent to calling [`crate::sdk::scope::file_matches_globs`] with
    /// [`Self::options`] and [`Self::file_path`], without allocating a path
    /// string on every call.
    #[must_use]
    pub fn file_matches_globs(&self, file: FileId) -> bool {
        let path = self
            .db
            .file(file)
            .map(|source| source.relative_path.as_str())
            .unwrap_or("<unknown>");
        self.compiled_scope().matches_globs(path)
    }

    /// Returns the stable ID of the current rule.
    pub fn rule_id(&self) -> &str {
        &self.rule.id
    }

    /// Returns read-only capability support information for the resolved plan.
    pub fn capability_support(&self) -> &CapabilitySupportView {
        &self.capability_support
    }

    /// Returns completeness information for the current rule's requested capabilities.
    ///
    /// A status of [`CapabilityCompletenessStatus::Unknown`](super::CapabilityCompletenessStatus)
    /// means the host could not prove completeness for that capability. Rules should
    /// not interpret missing telemetry as a clean repository.
    pub fn completeness(&self) -> &CompletenessView {
        &self.completeness
    }

    /// Paths paired with `file`'s relative path under the named `[path_contexts]` rule.
    pub fn path_context_related(&self, pair_name: &str, file: FileId) -> Vec<String> {
        let Some(source) = self.db.file(file) else {
            return Vec::new();
        };
        self.db
            .path_context_related(pair_name, &source.relative_path)
    }

    /// Returns a display path for a file ID, or `<unknown>` if missing.
    pub fn file_path(&self, file: FileId) -> String {
        self.db.path_for(file)
    }

    /// Adds a diagnostic for the current rule, applying severity overrides.
    pub fn report(&mut self, mut diagnostic: Diagnostic) {
        if let Some(severity) = self.options.severity {
            diagnostic.severity = severity;
        }
        self.diagnostics.push(diagnostic);
    }

    /// Reports an error diagnostic at a core span.
    pub fn error(&mut self, span: &Span, message: impl Into<String>) {
        let file = self.file_path(span.file);
        self.report(Diagnostic::error(
            self.rule.id.clone(),
            file,
            span.diagnostic_range(),
            message,
        ));
    }

    /// Reports a warning diagnostic at a core span.
    pub fn warn(&mut self, span: &Span, message: impl Into<String>) {
        let file = self.file_path(span.file);
        self.report(Diagnostic::warning(
            self.rule.id.clone(),
            file,
            span.diagnostic_range(),
            message,
        ));
    }

    /// Consumes the context and returns buffered diagnostics.
    pub fn into_diagnostics(self) -> Vec<Diagnostic> {
        self.diagnostics
    }
}

/// Test-only registry that exposes the [`Capabilities`]/[`Rule`] shape independent of `run_rules`.
/// Production runs use [`run_rules`] directly with `&[Rule]`.
#[cfg(all(test, feature = "engine"))]
#[derive(Default)]
pub(crate) struct RuleRegistry {
    rules: Vec<Rule>,
}

#[cfg(all(test, feature = "engine"))]
impl RuleRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn register(&mut self, rule: Rule) {
        self.rules.push(rule);
    }

    pub(crate) fn rules(&self) -> &[Rule] {
        &self.rules
    }
}

// Intentionally `pub` (not `pub(crate)`): `polint::_bench::core` glob-re-exports this for
// `polint-bench`, an external crate. `unreachable_pub` does not follow that path.
#[cfg(feature = "engine")]
#[allow(unreachable_pub)]
pub fn run_rules(
    db: &AnalysisDb,
    rules: &[Rule],
    options: &BTreeMap<String, RuleOptions>,
    enabled: Option<&BTreeSet<String>>,
    parallel: bool,
) -> Vec<Diagnostic> {
    let capability_support = CapabilitySupportView::empty();
    run_rules_with_capability_support(db, rules, options, enabled, parallel, &capability_support)
}

pub(crate) struct RuleRuntimeViews<'a> {
    capability_support: &'a CapabilitySupportView,
    completeness: &'a CompletenessView,
    runtime_blocked_rules: &'a BTreeSet<String>,
}

impl<'a> RuleRuntimeViews<'a> {
    pub(crate) fn new(
        capability_support: &'a CapabilitySupportView,
        completeness: &'a CompletenessView,
        runtime_blocked_rules: &'a BTreeSet<String>,
    ) -> Self {
        Self {
            capability_support,
            completeness,
            runtime_blocked_rules,
        }
    }
}

#[cfg(feature = "engine")]
pub(crate) fn run_rules_with_capability_support(
    db: &AnalysisDb,
    rules: &[Rule],
    options: &BTreeMap<String, RuleOptions>,
    enabled: Option<&BTreeSet<String>>,
    parallel: bool,
    capability_support: &CapabilitySupportView,
) -> Vec<Diagnostic> {
    let completeness = CompletenessView::unknown();
    let runtime_blocked_rules = BTreeSet::new();
    let runtime = RuleRuntimeViews::new(capability_support, &completeness, &runtime_blocked_rules);
    run_rules_with_runtime_provider_blockers(db, rules, options, enabled, parallel, &runtime)
}

#[cfg(feature = "engine")]
pub(crate) fn run_rules_with_runtime_provider_blockers(
    db: &AnalysisDb,
    rules: &[Rule],
    options: &BTreeMap<String, RuleOptions>,
    enabled: Option<&BTreeSet<String>>,
    parallel: bool,
    runtime: &RuleRuntimeViews<'_>,
) -> Vec<Diagnostic> {
    run_rules_observed(db, rules, options, enabled, parallel, runtime, None).diagnostics
}

/// How long each rule took on an earlier pass, keyed by rule id.
///
/// Only the order a parallel pass starts its rules in depends on these times.
/// Which rules run, what they report, and the order their results come back in
/// do not.
pub(crate) type RuleTimings = BTreeMap<String, Duration>;

/// The order a rule pass started its rules in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RuleStartOrder {
    /// The rules as registered: one after another in a sequential pass, or
    /// split across the workers when there are no recorded times to go by.
    #[default]
    Registration,
    /// The longest recorded time first.
    LongestFirst,
}

/// One rule's diagnostics, plus what its run measured when it ran.
#[derive(Default)]
struct RuleRunRow {
    diagnostics: Vec<Diagnostic>,
    ran: Option<RuleRunStats>,
}

/// What one rule that ran observed and how long it took.
struct RuleRunStats {
    rule_id: String,
    observed_events: u64,
    elapsed: Duration,
}

/// What one rule-execution pass produced.
#[derive(Debug, Default)]
pub(crate) struct RuleRunOutput {
    pub(crate) diagnostics: Vec<Diagnostic>,
    /// Operations each rule's policy queries examined, keyed by rule id.
    pub(crate) observed_events: BTreeMap<String, u64>,
    /// How long each rule that ran took, for ordering a later pass.
    pub(crate) timings: RuleTimings,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    pub(crate) start_order: RuleStartOrder,
}

/// Runs `rules` and merges their results in registration order.
///
/// A parallel pass given `timings` from an earlier pass starts the rules with
/// the longest recorded time first, so a rule that bounds the pass does not
/// wait behind shorter ones. Without them the parallel iterator splits the
/// rules across the workers as registered.
pub(crate) fn run_rules_observed(
    db: &AnalysisDb,
    rules: &[Rule],
    options: &BTreeMap<String, RuleOptions>,
    enabled: Option<&BTreeSet<String>>,
    parallel: bool,
    runtime: &RuleRuntimeViews<'_>,
    timings: Option<&RuleTimings>,
) -> RuleRunOutput {
    #[cfg(feature = "engine")]
    {
        run_rules_observed_impl(db, rules, options, enabled, parallel, runtime, timings, 0)
    }
    #[cfg(not(feature = "engine"))]
    {
        run_rules_observed_with_jobs(
            db,
            rules,
            options,
            enabled,
            parallel,
            runtime,
            timings,
            crate::jobs::resolved_job_count(),
        )
    }
}

#[cfg(not(feature = "engine"))]
#[expect(
    clippy::too_many_arguments,
    reason = "Thin-SDK dispatch helper mirrors run_rules_observed with an explicit worker budget for tests."
)]
pub(crate) fn run_rules_observed_with_jobs(
    db: &AnalysisDb,
    rules: &[Rule],
    options: &BTreeMap<String, RuleOptions>,
    enabled: Option<&BTreeSet<String>>,
    parallel: bool,
    runtime: &RuleRuntimeViews<'_>,
    timings: Option<&RuleTimings>,
    max_workers: usize,
) -> RuleRunOutput {
    run_rules_observed_impl(
        db,
        rules,
        options,
        enabled,
        parallel,
        runtime,
        timings,
        max_workers,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Shared rule-execution body parameterized by execution mode and worker budget."
)]
fn run_rules_observed_impl(
    db: &AnalysisDb,
    rules: &[Rule],
    options: &BTreeMap<String, RuleOptions>,
    enabled: Option<&BTreeSet<String>>,
    parallel: bool,
    runtime: &RuleRuntimeViews<'_>,
    timings: Option<&RuleTimings>,
    #[cfg_attr(feature = "engine", allow(unused_variables))] max_workers: usize,
) -> RuleRunOutput {
    let run_one = |rule: &Rule| -> RuleRunRow {
        let meta = match catch_unwind(AssertUnwindSafe(|| rule.meta())) {
            Ok(meta) => meta,
            Err(_) => {
                return RuleRunRow {
                    diagnostics: vec![internal_rule_error_for_id(
                        db,
                        "unknown",
                        "rule metadata panicked".to_string(),
                    )],
                    ran: None,
                };
            }
        };
        if let Some(enabled) = enabled
            && !enabled
                .iter()
                .any(|pattern| rule_id_matches(pattern, &meta.id))
        {
            return RuleRunRow::default();
        }
        if has_blocking_capability(&meta.id, runtime.capability_support)
            || runtime.runtime_blocked_rules.contains(&meta.id)
        {
            return RuleRunRow::default();
        }
        let rule_options = options.get(&meta.id).cloned().unwrap_or_default();
        let mut ctx = RuleCtx::with_runtime_views(
            db,
            meta.clone(),
            rule_options,
            runtime.capability_support.clone(),
            runtime.completeness.for_rule(&meta.id),
        );
        let started = Instant::now();
        // Rules run one at a time per worker, so the thread-local observation
        // counter belongs to this rule for the duration of its run.
        let _ = take_observed_events();
        let result = catch_unwind(AssertUnwindSafe(|| rule.run(db, &mut ctx)));
        let observed = take_observed_events();
        let elapsed = started.elapsed();
        #[cfg(feature = "engine")]
        tracing::info!(
            target: "polint::rules",
            rule = %meta.id,
            elapsed_ms = elapsed.as_millis() as u64,
            observed_events = observed,
            "rule finished"
        );
        let diagnostics = match result {
            Ok(Ok(())) => ctx.into_diagnostics(),
            Ok(Err(error)) => vec![internal_rule_error(db, &meta, error.to_string())],
            Err(_) => vec![internal_rule_error(db, &meta, "rule panicked".to_string())],
        };
        RuleRunRow {
            diagnostics,
            ran: Some(RuleRunStats {
                rule_id: meta.id,
                observed_events: observed,
                elapsed,
            }),
        }
    };

    let longest_first = timings
        .filter(|_| parallel)
        .and_then(|timings| longest_first_order(rules, timings));
    let (runs, start_order): (Vec<RuleRunRow>, RuleStartOrder) = match longest_first {
        Some(order) => {
            #[cfg(feature = "engine")]
            let rows = run_in_order(rules, &order, &run_one);
            #[cfg(not(feature = "engine"))]
            let rows = crate::jobs::run_bounded_in_order(&order, max_workers, |index| {
                run_one(&rules[index])
            });
            (rows, RuleStartOrder::LongestFirst)
        }
        None if parallel => {
            #[cfg(feature = "engine")]
            let rows = rules.par_iter().map(run_one).collect();
            #[cfg(not(feature = "engine"))]
            let rows = crate::jobs::run_bounded_indexed(rules.len(), max_workers, |index| {
                run_one(&rules[index])
            });
            (rows, RuleStartOrder::Registration)
        }
        None => (
            rules.iter().map(run_one).collect(),
            RuleStartOrder::Registration,
        ),
    };

    let mut diagnostics = Vec::new();
    let mut observed_events = BTreeMap::new();
    let mut timings = RuleTimings::new();
    for run in runs {
        diagnostics.extend(run.diagnostics);
        if let Some(stats) = run.ran {
            *observed_events.entry(stats.rule_id.clone()).or_insert(0) += stats.observed_events;
            let recorded = timings.entry(stats.rule_id).or_insert(Duration::ZERO);
            *recorded = (*recorded).max(stats.elapsed);
        }
    }

    RuleRunOutput {
        diagnostics: dedupe_diagnostics(diagnostics),
        observed_events,
        timings,
        start_order,
    }
}

/// Positions in `rules` in the order a timed pass starts them: rules with no
/// recorded time first, since any of them may be the longest, then the rest
/// from the longest recorded time down. Ties keep registration order.
///
/// `None` when no rule has a recorded time, so the pass starts its rules as
/// registered.
fn longest_first_order(rules: &[Rule], timings: &RuleTimings) -> Option<Vec<usize>> {
    let recorded: Vec<Option<Duration>> = rules
        .iter()
        .map(|rule| {
            catch_unwind(AssertUnwindSafe(|| rule.meta()))
                .ok()
                .and_then(|meta| timings.get(&meta.id).copied())
        })
        .collect();
    if recorded.iter().all(Option::is_none) {
        return None;
    }
    let mut order: Vec<usize> = (0..rules.len()).collect();
    crate::internal_core::sort_by_dyn(&mut order, |&left, &right| {
        (recorded[left].is_some(), Reverse(recorded[left]))
            .cmp(&(recorded[right].is_some(), Reverse(recorded[right])))
    });
    Some(order)
}

/// Runs every rule in `order`, a permutation of the positions in `rules`, on
/// the rayon workers, and returns their rows in registration order.
///
/// Each worker takes the next rule in `order` when its previous rule finishes,
/// so the rules listed first start first. A parallel iterator would instead
/// split the rule list in halves, and which half a worker steals would decide
/// when a long rule starts. A worker still runs one rule at a time, which the
/// thread-local observation counter relies on.
#[cfg(feature = "engine")]
fn run_in_order<F>(rules: &[Rule], order: &[usize], run_one: &F) -> Vec<RuleRunRow>
where
    F: Fn(&Rule) -> RuleRunRow + Sync,
{
    let next = AtomicUsize::new(0);
    let slots: Vec<OnceLock<RuleRunRow>> = rules.iter().map(|_| OnceLock::new()).collect();
    let workers = rayon::current_num_threads().min(order.len());
    rayon::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|_| {
                while let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _ = slots[index].set(run_one(&rules[index]));
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap_or_default())
        .collect()
}

fn has_blocking_capability(rule_id: &str, support: &CapabilitySupportView) -> bool {
    support.entries().iter().any(|entry| {
        entry.rules.iter().any(|entry_rule| entry_rule == rule_id)
            && entry.status != CapabilitySupportStatus::Supported
    })
}

fn internal_rule_error(db: &AnalysisDb, meta: &RuleMeta, message: String) -> Diagnostic {
    internal_rule_error_for_id(db, &meta.id, message)
}

fn internal_rule_error_for_id(db: &AnalysisDb, rule_id: &str, message: String) -> Diagnostic {
    let (file, range) = db
        .files()
        .first()
        .map(|file| (file.relative_path.clone(), DiagnosticRange::point(1, 1)))
        .unwrap_or_else(|| ("<workspace>".to_string(), DiagnosticRange::point(1, 1)));

    Diagnostic::error(
        format!("internal/{rule_id}"),
        file,
        range,
        format!("Rule `{rule_id}` failed: {message}"),
    )
}

pub(crate) fn rule_id_matches(pattern: &str, rule_id: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix("/*") {
        return rule_id.starts_with(&format!("{prefix}/"));
    }
    pattern == rule_id
}

#[cfg(all(test, feature = "engine"))]
pub(crate) fn span_from_byte_range(
    file: FileId,
    source: &str,
    start_byte: usize,
    end_byte: usize,
) -> Span {
    let start_byte = start_byte.min(source.len());
    let end_byte = end_byte.min(source.len()).max(start_byte);
    let (start_line, start_col) = line_col(source, start_byte);
    let (end_line, end_col) = line_col(source, end_byte);
    Span::new(
        file,
        start_byte as u32,
        end_byte as u32,
        start_line,
        start_col,
        end_line,
        end_col,
    )
}

#[cfg(all(test, feature = "engine"))]
pub(crate) fn line_col(source: &str, byte_offset: usize) -> (u32, u32) {
    let mut line = 1_u32;
    let mut col = 1_u32;
    let limit = byte_offset.min(source.len());
    for (idx, ch) in source.char_indices() {
        if idx >= limit {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

#[cfg(test)]
mod rule_config_value_tests {
    use super::RuleConfigValue;

    /// Rules format their settings for messages; the thin SDK build must keep
    /// the same `Display` the engine build has.
    #[test]
    fn rule_config_values_format_in_every_feature_set() {
        let value = RuleConfigValue::from("strict");
        assert_eq!(format!("{value}"), "\"strict\"");
        assert_eq!(format!("{}", RuleConfigValue::from(3)), "3");
    }

    #[test]
    fn rule_ctx_scope_helpers_compile_lazily_and_match_free_scope_api() {
        use super::{AnalysisDb, FileId, RuleCtx, RuleKind, RuleMeta, RuleOptions, Severity};
        use crate::sdk::scope::{file_in_scope, file_matches_globs};
        use std::path::PathBuf;

        let mut db = AnalysisDb::new();
        let in_scope_file = db.add_file(
            PathBuf::from("src/service.ts"),
            "src/service.ts".to_string(),
            "export const ok = true;\n".to_string(),
        );
        let allowed_file = db.add_file(
            PathBuf::from("src/exact.ts"),
            "src/exact.ts".to_string(),
            "export const ok = true;\n".to_string(),
        );
        let generated_file = db.add_file(
            PathBuf::from("src/generated/out.ts"),
            "src/generated/out.ts".to_string(),
            "export const ok = true;\n".to_string(),
        );
        let missing_file = FileId::from_raw(999);

        let options = RuleOptions {
            files: vec!["./src/**/*.ts".to_string()],
            allow_files: vec!["**/generated/**".to_string()],
            allow: vec!["src/exact.ts".to_string()],
            ..RuleOptions::default()
        };
        let meta = RuleMeta {
            id: "local/scope-helper".to_string(),
            description: "Scope helper check".to_string(),
            severity: Severity::Warn,
            kind: RuleKind::Check,
        };
        let ctx = RuleCtx::new(&db, meta, options);
        assert!(ctx.compiled_scope.get().is_none());

        for file in [in_scope_file, allowed_file, generated_file, missing_file] {
            let path = ctx.file_path(file);
            assert_eq!(ctx.file_in_scope(file), file_in_scope(ctx.options(), &path));
            assert_eq!(
                ctx.file_matches_globs(file),
                file_matches_globs(ctx.options(), &path)
            );
            assert_eq!(
                ctx.path_in_scope(&path),
                file_in_scope(ctx.options(), &path)
            );
            assert_eq!(
                ctx.path_matches_globs(&path),
                file_matches_globs(ctx.options(), &path)
            );
        }
        assert!(ctx.compiled_scope.get().is_some());
        assert!(ctx.file_in_scope(in_scope_file));
        assert!(!ctx.file_in_scope(allowed_file));
        assert!(ctx.file_matches_globs(allowed_file));
        assert!(!ctx.file_matches_globs(generated_file));
        assert!(!ctx.file_in_scope(missing_file));
    }
}

#[cfg(all(test, not(feature = "engine")))]
mod thin_rule_dispatch_tests {
    use super::*;
    use crate::core::Capabilities;
    use std::sync::Mutex;

    fn test_meta(id: &'static str) -> RuleMeta {
        RuleMeta {
            id: id.to_string(),
            description: format!("Thin dispatch test rule {id}"),
            severity: Severity::Warn,
            kind: RuleKind::Check,
        }
    }

    fn make_logged_rule(
        id: &'static str,
        events: u64,
        log: &Arc<Mutex<Vec<&'static str>>>,
    ) -> Rule {
        let log = Arc::clone(log);
        Rule::from_erased_parts(
            Arc::new(move || test_meta(id)),
            Arc::new(Capabilities::new),
            Arc::from([]),
            Arc::new(move |_db, ctx| {
                log.lock().unwrap().push(id);
                observe_events(events);
                ctx.report(
                    Diagnostic::new(
                        id,
                        Severity::Warn,
                        "src/sample.ts",
                        DiagnosticRange::point(1, 1),
                        format!("finding from {id}"),
                    )
                    .with_fingerprint(id),
                );
                Ok(())
            }),
        )
    }

    fn make_panicking_rule(id: &'static str) -> Rule {
        Rule::from_erased_parts(
            Arc::new(move || test_meta(id)),
            Arc::new(Capabilities::new),
            Arc::from([]),
            Arc::new(move |_db, _ctx| {
                observe_events(9);
                panic!("deliberate thin rule panic");
            }),
        )
    }

    fn make_meta_panic_rule() -> Rule {
        Rule::from_erased_parts(
            Arc::new(|| panic!("deliberate metadata panic")),
            Arc::new(Capabilities::new),
            Arc::from([]),
            Arc::new(|_db, _ctx| Ok(())),
        )
    }

    fn make_tied_rule(id: &'static str, severity: Severity) -> Rule {
        Rule::from_erased_parts(
            Arc::new(move || test_meta(id)),
            Arc::new(Capabilities::new),
            Arc::from([]),
            Arc::new(move |_db, ctx| {
                ctx.report(
                    Diagnostic::new(
                        "local/tied",
                        severity,
                        "src/sample.ts",
                        DiagnosticRange::point(2, 1),
                        "tied report",
                    )
                    .with_fingerprint("tied-fp"),
                );
                Ok(())
            }),
        )
    }

    fn run_pass(
        rules: &[Rule],
        parallel: bool,
        timings: Option<&RuleTimings>,
        jobs: usize,
    ) -> RuleRunOutput {
        let db = AnalysisDb::new();
        let support = CapabilitySupportView::empty();
        let completeness = CompletenessView::unknown();
        let blocked = BTreeSet::new();
        let runtime = RuleRuntimeViews::new(&support, &completeness, &blocked);
        run_rules_observed_with_jobs(
            &db,
            rules,
            &BTreeMap::new(),
            None,
            parallel,
            &runtime,
            timings,
            jobs,
        )
    }

    #[test]
    fn thin_dispatch_orders_unknown_then_longest_with_stable_ties() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let rules = vec![
            make_logged_rule("local/a", 1, &log),
            make_logged_rule("local/b", 2, &log),
            make_logged_rule("local/c", 3, &log),
            make_logged_rule("local/d", 4, &log),
            make_logged_rule("local/e", 5, &log),
        ];
        // a and d are unknown (must start first in registration order),
        // c (30ms) > b (10ms) == e (10ms, tie keeps b before e).
        let recorded = RuleTimings::from([
            ("local/b".to_string(), Duration::from_millis(10)),
            ("local/c".to_string(), Duration::from_millis(30)),
            ("local/e".to_string(), Duration::from_millis(10)),
        ]);

        let output = run_pass(&rules, true, Some(&recorded), 1);
        assert_eq!(output.start_order, RuleStartOrder::LongestFirst);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["local/a", "local/d", "local/c", "local/b", "local/e"]
        );

        // Sequential mode ignores timings and preserves registration order.
        log.lock().unwrap().clear();
        let seq = run_pass(&rules, false, Some(&recorded), 4);
        assert_eq!(seq.start_order, RuleStartOrder::Registration);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["local/a", "local/b", "local/c", "local/d", "local/e"]
        );
        assert_eq!(output.diagnostics, seq.diagnostics);
        assert_eq!(output.observed_events, seq.observed_events);
    }

    #[test]
    fn thin_dispatch_isolates_panics_and_preserves_registration_dedupe_and_stress_parity() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let rules = vec![
            make_logged_rule("local/first", 3, &log),
            make_tied_rule("local/tied-warn", Severity::Warn),
            make_panicking_rule("local/panics"),
            make_meta_panic_rule(),
            make_logged_rule("local/second", 5, &log),
            make_tied_rule("local/tied-error", Severity::Error),
            make_logged_rule("local/first", 2, &log),
        ];
        let expected = run_pass(&rules, false, None, 1);
        assert!(
            expected
                .diagnostics
                .iter()
                .any(|d| d.rule_id == "internal/local/panics")
        );
        assert!(
            expected
                .diagnostics
                .iter()
                .any(|d| d.rule_id == "internal/unknown")
        );
        assert_eq!(expected.observed_events.get("local/first"), Some(&5));
        assert_eq!(expected.observed_events.get("local/second"), Some(&5));
        assert_eq!(expected.observed_events.get("local/panics"), Some(&9));

        let recorded = RuleTimings::from([
            ("local/panics".to_string(), Duration::from_millis(50)),
            ("local/second".to_string(), Duration::from_millis(25)),
            ("local/first".to_string(), Duration::from_millis(10)),
        ]);
        let auto_jobs = crate::jobs::resolve_job_count(
            crate::jobs::JobsSpec::Auto,
            crate::jobs::available_cpus(),
        );

        for _round in 0..8 {
            for jobs in [1usize, 2, 4, auto_jobs] {
                let untimed = run_pass(&rules, true, None, jobs);
                assert_eq!(untimed.diagnostics, expected.diagnostics);
                assert_eq!(untimed.observed_events, expected.observed_events);
                assert_eq!(untimed.start_order, RuleStartOrder::Registration);

                let timed = run_pass(&rules, true, Some(&recorded), jobs);
                assert_eq!(timed.diagnostics, expected.diagnostics);
                assert_eq!(timed.observed_events, expected.observed_events);
                assert_eq!(timed.start_order, RuleStartOrder::LongestFirst);
                assert!(timed.timings.contains_key("local/first"));
                assert!(timed.timings.contains_key("local/panics"));
            }
        }
    }

    #[test]
    fn thin_dispatch_handles_empty_and_single_rule_lists() {
        let empty = run_pass(&[], true, None, 2);
        assert!(empty.diagnostics.is_empty());
        assert!(empty.observed_events.is_empty());

        let log = Arc::new(Mutex::new(Vec::new()));
        let single = run_pass(&[make_logged_rule("local/only", 7, &log)], true, None, 4);
        assert_eq!(single.diagnostics.len(), 1);
        assert_eq!(single.observed_events.get("local/only"), Some(&7));
    }
}
