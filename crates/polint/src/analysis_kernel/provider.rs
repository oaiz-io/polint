use super::host;
use super::incremental::{CacheStats, Digest, DigestKind, InputSnapshot};
use crate::analysis::summaries::provider::SccClosureProviderOutput;
use crate::analysis_api::ProviderExecution;
use crate::analysis_plan::{AnalysisPlan, FactDemand};
use crate::cache::Cache;
use crate::config::LoadedConfig;
use crate::core::{AnalysisDb, CapabilitySupportView};
use crate::diagnostics::{Diagnostic, TextRange};
use crate::frontend::{LanguageIdRegistryExt, LanguageRegistryExt};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(crate) use crate::analysis_api::{
    CachePolicy, PrecisionCeiling, Provider, ProviderCtx, ProviderKind, ProviderManifest,
    ProviderRunResult, SchemaVersion,
};

/// Facade-local view over [`ProviderCtx`] for providers that still live in this crate.
struct CtxHandle<'a> {
    db: &'a mut AnalysisDb,
    cache: Cache,
    loaded: LoadedConfig,
    input_snapshot: Option<Arc<InputSnapshot>>,
    config_digest: &'a str,
    rule_digest: &'a str,
    plan: AnalysisPlan,
    #[allow(dead_code)]
    parallel: bool,
    upstream_digests: &'a BTreeMap<&'static str, Digest>,
    capability_support: CapabilitySupportView,
    scc_closure: Option<SccClosureProviderOutput>,
    ts_resolver_config: crate::ts::module_graph::TsResolverConfig,
}

impl<'a> CtxHandle<'a> {
    fn from_ctx(ctx: &'a mut ProviderCtx<'_>) -> Self {
        let config_digest = ctx.config_digest;
        let rule_digest = ctx.rule_digest;
        let parallel = ctx.parallel;
        let upstream_digests = ctx.upstream_digests;
        let db = crate::analysis_api::FactDatabase::as_any_mut(ctx.facts)
            .downcast_mut::<AnalysisDb>()
            .expect("facade AnalysisDb host");
        let (
            cache,
            loaded,
            input_snapshot,
            plan,
            capability_support,
            scc_closure,
            ts_resolver_config,
        ) = host::with_provider_host_session_mut(|session| {
            (
                session.cache.clone(),
                session.loaded.clone(),
                session.input_snapshot.as_ref().map(Arc::clone),
                session.plan.clone(),
                session.capability_support.clone(),
                session.scc_closure.take(),
                session.ts_resolver_config.clone(),
            )
        });
        Self {
            db,
            cache,
            loaded,
            input_snapshot,
            config_digest,
            rule_digest,
            plan,
            parallel,
            upstream_digests,
            capability_support,
            scc_closure,
            ts_resolver_config,
        }
    }

    /// Returns the shared [`InputSnapshot`], building and caching it once via
    /// the host session. Acts as a defensive fallback if a provider reads the
    /// snapshot on an unexpected path after lazy initialization.
    fn ensure_input_snapshot(&mut self) -> Arc<InputSnapshot> {
        if let Some(snapshot) = &self.input_snapshot {
            return Arc::clone(snapshot);
        }
        let db: &AnalysisDb = self.db;
        let config_digest = self.config_digest;
        let rule_digest = self.rule_digest;
        let snapshot = host::with_provider_host_session_mut(|session| {
            session.get_or_build_input_snapshot(db, config_digest, rule_digest)
        });
        self.input_snapshot = Some(Arc::clone(&snapshot));
        snapshot
    }

    fn dependency_digest(&self, provider_id: &'static str) -> Digest {
        let digest = self
            .upstream_digests
            .get(provider_id)
            .cloned()
            .unwrap_or_else(|| Digest::absent(DigestKind::ProviderOutput, provider_id));
        debug_assert!(
            self.db.skip_in_memory_digests()
                || digest != Digest::skipped_in_memory_output(provider_id),
            "persisted cache consumer must never key on a skipped in-memory sentinel digest"
        );
        digest
    }
}

impl Drop for CtxHandle<'_> {
    fn drop(&mut self) {
        host::with_provider_host_session_mut(|session| {
            session.capability_support = self.capability_support.clone();
            session.scc_closure = self.scc_closure.take();
        });
    }
}

fn manifest_by_id(id: &'static str) -> &'static ProviderManifest {
    provider_manifests()
        .iter()
        .find(|manifest| manifest.id == id)
        .unwrap_or_else(|| panic!("missing provider manifest {id}"))
}

pub(crate) struct SourceProvider;

impl Provider for SourceProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.source")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        // Source discovery has no provider-output dependencies; the map is empty here.
        debug_assert!(ctx.upstream_digests.is_empty());
        // Source files are already loaded into the db before providers run;
        // this stage only records the discovery provider output metadata.
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: Vec::new(),
            cache_stats: CacheStats::default(),
            output_digest: None,
            execution: Default::default(),
        }
    }
}

pub(crate) struct GoSyntaxProvider;

impl Provider for GoSyntaxProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.go.syntax")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        run_registered_frontend_syntax(ctx, "go")
    }
}

pub(crate) struct TsSyntaxProvider;

impl Provider for TsSyntaxProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.ts.syntax")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        run_registered_frontend_syntax(ctx, "ts")
    }
}

fn run_registered_frontend_syntax(
    ctx: &mut ProviderCtx<'_>,
    frontend_name: &'static str,
) -> ProviderRunResult {
    let registry = crate::frontend::frontend_registry();
    let frontend = registry
        .by_name(frontend_name)
        .unwrap_or_else(|| panic!("missing language frontend {frontend_name}"));
    let frontend_id = frontend.id();
    if frontend.profile().name != frontend_name {
        panic!(
            "frontend profile name {} != requested {frontend_name}",
            frontend.profile().name
        );
    }
    let _ = (
        frontend.profile().family,
        frontend.profile().produces,
        frontend.profile().precision_ceiling,
        frontend_id.to_public_language(),
    );
    // Clone matching files so AnalysisUnit does not borrow the fact DB across `analyze`.
    let db = crate::analysis_api::FactDatabase::as_any_mut(ctx.facts)
        .downcast_mut::<AnalysisDb>()
        .expect("facade AnalysisDb host");
    let owned: Vec<crate::core::SourceFile> = db
        .files()
        .iter()
        .filter(|file| file.language.id() == frontend_id)
        .cloned()
        .collect();
    debug_assert!(
        owned.iter().all(|file| registry
            .scheduled_for(&file.path)
            .iter()
            .any(|candidate| candidate.id() == frontend_id)),
        "Language::id selection must agree with scheduled_for"
    );
    let files: Vec<&crate::core::SourceFile> = owned.iter().collect();
    let root = host::with_provider_host_session_mut(|session| session.loaded.root.clone());
    let unit = crate::frontend::AnalysisUnit {
        files: &files,
        root: &root,
    };
    frontend.analyze(ctx, &unit)
}

pub(crate) struct ModuleGraphProvider;

impl Provider for ModuleGraphProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.module_graph")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation = crate::module_graph::derive_requested_module_graph_with_resolver_config(
            ctx.db,
            &ctx.loaded,
            &ctx.plan,
            &ctx.cache,
            &input_snapshot,
            self.manifest(),
            vec![
                ctx.dependency_digest("polint.go.syntax"),
                ctx.dependency_digest("polint.ts.syntax"),
            ],
            &ctx.ts_resolver_config,
        );
        let updated = derivation.support_view(&ctx.capability_support);
        ctx.capability_support = updated;
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: ProviderExecution::Succeeded,
        }
    }
}

pub(crate) struct SymbolGraphProvider;

impl Provider for SymbolGraphProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.symbol_graph")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation = crate::symbol_graph::derive_requested_symbols_with_cache_stats(
            ctx.db,
            &ctx.loaded,
            &ctx.plan,
            &ctx.cache,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.module_graph"),
            vec![
                ctx.dependency_digest("polint.go.syntax"),
                ctx.dependency_digest("polint.ts.syntax"),
            ],
        );
        let updated = derivation.support_view(&ctx.capability_support);
        ctx.capability_support = updated;
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: ProviderExecution::Succeeded,
        }
    }
}

pub(crate) struct ModuleTopologyProvider;

impl Provider for ModuleTopologyProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.module_topology")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation = crate::module_graph::derive_module_topology_with_cache_stats(
            ctx.db,
            &ctx.cache,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.module_graph"),
            ctx.dependency_digest("polint.symbol_graph"),
        );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: ProviderExecution::Succeeded,
        }
    }
}

pub(crate) struct SemanticMirProvider;

impl Provider for SemanticMirProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.semantic_mir")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation = crate::analysis::provider::derive_semantic_mir_with_cache_stats(
            ctx.db,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.module_topology"),
            ctx.dependency_digest("polint.symbol_graph"),
            vec![
                ctx.dependency_digest("polint.go.syntax"),
                ctx.dependency_digest("polint.ts.syntax"),
            ],
        );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct CfgProvider;

impl Provider for CfgProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.cfg")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derived_relations = control_or_data_flow_requested(&ctx.plan, ctx.db);
        let lower_go = go_control_flow_requested(&ctx.plan, ctx.db);
        let lower_ts = derived_relations || ctx.plan.requests_per_point_domain_facts();
        let derivation = crate::analysis::cfg::provider::derive_cfg_with_cache_stats(
            ctx.db,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.semantic_mir"),
            vec![
                ctx.dependency_digest("polint.go.syntax"),
                ctx.dependency_digest("polint.ts.syntax"),
            ],
            derived_relations,
            lower_go,
            lower_ts,
        );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct CallsProvider;

impl Provider for CallsProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.calls")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        // The Go semantic sidecar runs first so its per-site callees can resolve Go
        // call sites; when it did not run, the inputs are empty and every site keeps
        // the name-based resolution.
        #[cfg(feature = "lang-go")]
        let typed_inputs = crate::go::typed_calls::go_typed_call_inputs(
            ctx.db,
            ctx.loaded
                .config
                .solver
                .to_go_sub_budget()
                .max_candidates_per_callsite,
        );
        #[cfg(not(feature = "lang-go"))]
        let typed_inputs = crate::analysis_neutral::calls::typed::TypedCallInputs::default();
        // Capability-closure only schedules this provider when the deep stack runs;
        // SEMANTIC/CFG/FULL triggers are identical, so the call-sites-only path is gone.
        let derivation = crate::analysis::calls::provider::derive_calls_with_cache_stats(
            ctx.db,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.semantic_mir"),
            ctx.dependency_digest("polint.cfg"),
            ctx.dependency_digest("polint.symbol_graph"),
            ctx.dependency_digest("polint.module_topology"),
            vec![
                ctx.dependency_digest("polint.go.syntax"),
                ctx.dependency_digest("polint.ts.syntax"),
            ],
            crate::analysis_neutral::calls::provider::TypedCalls {
                inputs: &typed_inputs,
                output_digest: ctx.dependency_digest("polint.go.semantic"),
            },
        );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct GoSemanticProvider;

impl Provider for GoSemanticProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.go.semantic")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let ctx = CtxHandle::from_ctx(ctx);
        let root = ctx.loaded.root.clone();
        let go_settings = ctx.loaded.config.languages.go.clone();
        let config_digest = ctx.config_digest;
        let go_syntax_digest = ctx.dependency_digest("polint.go.syntax");
        let sidecar_cache_dir = ctx.cache.sidecar_cache_dir();
        let (isolated_package_build, prefetch) =
            crate::analysis_kernel::host::with_provider_host_session_mut(|session| {
                (
                    session.isolated_package_build,
                    session.go_semantic_prefetch.take(),
                )
            });
        let request = if isolated_package_build {
            crate::go::semantic::provider::GoSemanticRequest::default()
        } else {
            go_semantic_request(&ctx.plan, &root)
        };
        let derivation = crate::go::semantic::provider::derive_go_semantic_with_cache_stats(
            ctx.db,
            &root,
            &go_settings,
            config_digest,
            self.manifest(),
            go_syntax_digest,
            crate::go::semantic::provider::GoSemanticSidecarAccess {
                cache_dir: if isolated_package_build {
                    None
                } else {
                    sidecar_cache_dir.as_deref()
                },
                prefetch: if isolated_package_build {
                    None
                } else {
                    prefetch
                },
                request,
            },
        );
        ProviderRunResult {
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
            counts: derivation.counts,
        }
    }
}

pub(crate) struct TsTypesProvider;

impl Provider for TsTypesProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.ts.types")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let ctx = CtxHandle::from_ctx(ctx);
        let root = ctx.loaded.root.clone();
        let ts_settings = ctx.loaded.config.languages.ts.clone();
        let config_digest = ctx.config_digest;
        let ts_syntax_digest = ctx.dependency_digest("polint.ts.syntax");
        let sidecar_cache_dir = ctx.cache.sidecar_cache_dir();
        let derivation = crate::analysis::ts_types::provider::derive_ts_types(
            ctx.db,
            &root,
            &ts_settings,
            config_digest,
            self.manifest(),
            ts_syntax_digest,
            crate::analysis::ts_types::provider::TsTypesSidecarAccess {
                cache_dir: sidecar_cache_dir.as_deref(),
            },
        );
        ProviderRunResult {
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
            counts: derivation.counts,
        }
    }
}

pub(crate) struct IdentityProvider;

impl Provider for IdentityProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.identity")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation = crate::analysis::identity::provider::derive_identity_with_cache_stats(
            ctx.db,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.calls"),
            ctx.dependency_digest("polint.go.semantic"),
        );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct AbstractDomainsProvider;

impl Provider for AbstractDomainsProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.abstract_domains")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        // The summaries are the only shipped reader of domain facts, and they read
        // function-entry and block-entry reachability, so control flow and data
        // flow get that compact materialization. A plan that stops at call
        // resolution builds no summaries and gets no domain facts at all. The
        // per-point states, which on a calls or dataflow run used to be most of
        // the run's time and memory, are kept only when a plan asks for them.
        let derivation = if ctx.plan.requests_per_point_domain_facts() {
            crate::analysis::domains::provider::derive_abstract_domains_with_cache_stats(
                ctx.db,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.semantic_mir"),
                ctx.dependency_digest("polint.cfg"),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
                vec![
                    ctx.dependency_digest("polint.go.syntax"),
                    ctx.dependency_digest("polint.ts.syntax"),
                ],
            )
        } else if !control_or_data_flow_requested(&ctx.plan, ctx.db) {
            crate::analysis::domains::provider::derive_skipped_abstract_domains_with_cache_stats(
                ctx.db,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.semantic_mir"),
                ctx.dependency_digest("polint.cfg"),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
                vec![
                    ctx.dependency_digest("polint.go.syntax"),
                    ctx.dependency_digest("polint.ts.syntax"),
                ],
            )
        } else {
            crate::analysis::domains::provider::derive_summary_input_abstract_domains_with_cache_stats(ctx.db,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.semantic_mir"),
                ctx.dependency_digest("polint.cfg"),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
                vec![
                    ctx.dependency_digest("polint.go.syntax"),
                    ctx.dependency_digest("polint.ts.syntax"),
                ],
            )
        };
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: ProviderExecution::Succeeded,
        }
    }
}

pub(crate) struct DirectSummariesProvider;

impl Provider for DirectSummariesProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.direct_summaries")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        if !control_or_data_flow_requested(&ctx.plan, ctx.db) {
            return skipped_summaries(&mut ctx, self.manifest());
        }
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation =
            crate::analysis::summaries::provider::derive_direct_summaries_with_cache_stats(
                ctx.db,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.semantic_mir"),
                ctx.dependency_digest("polint.cfg"),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.abstract_domains"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
                vec![
                    ctx.dependency_digest("polint.go.syntax"),
                    ctx.dependency_digest("polint.ts.syntax"),
                ],
            );
        debug_assert!(derivation.output_digest.is_some());
        let mut diagnostics = derivation.diagnostics;
        let cache_stats = derivation.cache_stats;

        let started = std::time::Instant::now();
        let scc_closure = crate::analysis::summaries::provider::run_scc_closure_with_cache(
            ctx.db,
            &ctx.cache,
            ctx.config_digest,
            ctx.rule_digest,
            ctx.plan.digest(),
        );
        tracing::debug!(target: "polint::kernel::stage", provider = "polint.direct_summaries", step = "scc_closure", elapsed_ms = started.elapsed().as_millis() as u64, "provider step");
        diagnostics.extend(scc_closure.diagnostics.clone());
        ctx.scc_closure = Some(scc_closure);

        let output_digest = if ctx.db.skip_in_memory_digests() {
            Digest::skipped_in_memory_output(self.manifest().id)
        } else {
            let final_direct_summaries_output = crate::analysis::summaries::store::SummaryOutput {
                summaries: ctx.db.summary_facts().to_vec(),
                events: ctx.db.summary_events().to_vec(),
            };
            let go_ts = [
                ctx.dependency_digest("polint.go.syntax"),
                ctx.dependency_digest("polint.ts.syntax"),
            ];
            let interner = ctx.db.stable_key_interner();
            crate::analysis::summaries::provider::direct_summaries_output_digest(
                self.manifest(),
                &input_snapshot,
                &ctx.dependency_digest("polint.semantic_mir"),
                &ctx.dependency_digest("polint.cfg"),
                &ctx.dependency_digest("polint.calls"),
                &ctx.dependency_digest("polint.abstract_domains"),
                &ctx.dependency_digest("polint.symbol_graph"),
                &ctx.dependency_digest("polint.module_topology"),
                &go_ts,
                &interner,
                &crate::analysis::summaries::provider::callable_stable_key_map(ctx.db),
                &final_direct_summaries_output,
            )
        };
        ProviderRunResult {
            counts: Default::default(),
            diagnostics,
            cache_stats,
            output_digest: Some(output_digest),
            execution: derivation.execution,
        }
    }
}

pub(crate) struct EntrypointsProvider;

impl Provider for EntrypointsProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.entrypoints")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation =
            crate::analysis::entrypoints::provider::derive_entrypoints_with_cache_stats(
                ctx.db,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.semantic_mir"),
                ctx.dependency_digest("polint.cfg"),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
                vec![
                    ctx.dependency_digest("polint.go.syntax"),
                    ctx.dependency_digest("polint.ts.syntax"),
                ],
            );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct ReachabilityProvider;

impl Provider for ReachabilityProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.reachability")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation =
            crate::analysis::reachability::provider::derive_reachability_with_cache_stats(
                ctx.db,
                &input_snapshot,
                self.manifest(),
                &ctx.loaded.config.reachability.roots,
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.entrypoints"),
                ctx.dependency_digest("polint.identity"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
            );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct ExtensionsProvider;

impl Provider for ExtensionsProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.extensions")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let isolated_package_build =
            host::with_provider_host_session_mut(|session| session.isolated_package_build);
        let derivation = if isolated_package_build {
            crate::analysis::extensions::provider::derive_absent_extension_provider_outputs(
                ctx.db,
                &input_snapshot,
                self.manifest(),
            )
        } else {
            crate::analysis::extensions::provider::derive_extension_provider_outputs_with_cache_stats(
                ctx.db,
                &ctx.loaded.root,
                &input_snapshot,
                self.manifest(),
            )
        };
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

/// Stores no summaries, for a run whose capabilities stop at call resolution:
/// data flow and the control-flow queries read summaries, call resolution does
/// not. The digest still names the domains it was built over, whose skipped
/// materialisation is part of their own digest.
fn skipped_summaries(
    ctx: &mut CtxHandle<'_>,
    manifest: &'static ProviderManifest,
) -> ProviderRunResult {
    let empty = crate::analysis::summaries::store::SummaryOutput::default();
    ctx.db.replace_summary_facts(empty.clone());
    let output_digest = if ctx.db.skip_in_memory_digests() {
        Digest::skipped_in_memory_output(manifest.id)
    } else {
        let input_snapshot = ctx.ensure_input_snapshot();
        let go_ts = [
            ctx.dependency_digest("polint.go.syntax"),
            ctx.dependency_digest("polint.ts.syntax"),
        ];
        let interner = ctx.db.stable_key_interner();
        crate::analysis::summaries::provider::direct_summaries_output_digest(
            manifest,
            &input_snapshot,
            &ctx.dependency_digest("polint.semantic_mir"),
            &ctx.dependency_digest("polint.cfg"),
            &ctx.dependency_digest("polint.calls"),
            &ctx.dependency_digest("polint.abstract_domains"),
            &ctx.dependency_digest("polint.symbol_graph"),
            &ctx.dependency_digest("polint.module_topology"),
            &go_ts,
            &interner,
            &crate::analysis::summaries::provider::callable_stable_key_map(ctx.db),
            &empty,
        )
    };
    ProviderRunResult {
        counts: Default::default(),
        diagnostics: Vec::new(),
        cache_stats: CacheStats::default(),
        output_digest: Some(output_digest),
        execution: Default::default(),
    }
}

pub(super) fn solver_budget_from_loaded(
    loaded: &LoadedConfig,
) -> crate::analysis::solver::budget::SolverBudget {
    crate::analysis::solver::budget::SolverBudget {
        go: loaded.config.solver.to_go_sub_budget(),
        ..crate::analysis::solver::budget::SolverBudget::default()
    }
}

pub(crate) struct TypeValueAliasProvider;

impl Provider for TypeValueAliasProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.type_value_alias")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let go_points_to = go_points_to_requested(&ctx.plan, ctx.db);
        let copies_only = ctx.plan.requests_capability("call_graph")
            && !control_or_data_flow_requested(&ctx.plan, ctx.db)
            && !ctx.plan.requests_per_point_domain_facts()
            && ctx.db.extension_facts().is_empty()
            && ctx
                .db
                .files()
                .iter()
                .all(|file| file.language.is_ts_family());
        let derivation =
            crate::analysis::types::provider::derive_type_value_alias_with_go_points_to(
                ctx.db,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.semantic_mir"),
                ctx.dependency_digest("polint.cfg"),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.abstract_domains"),
                ctx.dependency_digest("polint.direct_summaries"),
                ctx.dependency_digest("polint.entrypoints"),
                ctx.dependency_digest("polint.extensions"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
                vec![
                    ctx.dependency_digest("polint.go.syntax"),
                    ctx.dependency_digest("polint.ts.syntax"),
                ],
                go_points_to,
                copies_only,
            );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct SemanticGraphProvider;

impl Provider for SemanticGraphProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.semantic_graph")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let solver_budget = solver_budget_from_loaded(&ctx.loaded);
        let go_points_to = go_points_to_requested(&ctx.plan, ctx.db);
        let (capture_ts_package_flows, isolated_package_build, prepared_ts_package_projection) =
            host::with_provider_host_session_mut(|session| {
                (
                    session.capture_ts_package_flows,
                    session.isolated_package_build,
                    session.prepared_ts_package_projection.take(),
                )
            });
        let go_points_to = !isolated_package_build && go_points_to;
        let flows = !isolated_package_build && graph_data_flow_requested(&ctx.plan, ctx.db);
        ctx.db.set_reads_flow_names(flows);
        let derivation =
            crate::analysis::semantic_graph::provider::derive_semantic_graph_with_options(
                ctx.db,
                &ctx.loaded,
                solver_budget.adaptation,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.identity"),
                ctx.dependency_digest("polint.abstract_domains"),
                ctx.dependency_digest("polint.entrypoints"),
                ctx.dependency_digest("polint.reachability"),
                ctx.dependency_digest("polint.type_value_alias"),
                ctx.dependency_digest("polint.symbol_graph"),
                ctx.dependency_digest("polint.module_topology"),
                ctx.dependency_digest("polint.go.syntax"),
                ctx.dependency_digest("polint.ts.syntax"),
                ctx.dependency_digest("polint.semantic_mir"),
                ctx.dependency_digest("polint.go.semantic"),
                go_points_to,
                capture_ts_package_flows,
                !isolated_package_build,
                prepared_ts_package_projection.as_ref(),
            );
        if let Some(capture) = derivation.ts_package_capture {
            host::with_provider_host_session_mut(|session| {
                session.ts_package_capture = Some(capture);
            });
        }
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct SolverProvider;

impl Provider for SolverProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.solver")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let go_points_to = go_points_to_requested(&ctx.plan, ctx.db);
        let derivation = crate::analysis::solver::provider::derive_solver_with_go_points_to(
            ctx.db,
            &input_snapshot,
            self.manifest(),
            solver_budget_from_loaded(&ctx.loaded),
            ctx.dependency_digest("polint.semantic_graph"),
            ctx.dependency_digest("polint.type_value_alias"),
            ctx.dependency_digest("polint.go.semantic"),
            go_points_to,
        );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct RefinedCallsProvider;

impl Provider for RefinedCallsProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.refined_calls")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation =
            crate::analysis::refined_calls::provider::derive_refined_calls_with_cache_stats(
                ctx.db,
                &input_snapshot,
                self.manifest(),
                ctx.dependency_digest("polint.calls"),
                ctx.dependency_digest("polint.entrypoints"),
                ctx.dependency_digest("polint.direct_summaries"),
                ctx.dependency_digest("polint.type_value_alias"),
                ctx.dependency_digest("polint.extensions"),
                ctx.dependency_digest("polint.solver"),
            );
        let mut result = ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        };
        if matches!(result.execution, ProviderExecution::Succeeded) {
            apply_corrections(&mut ctx, &mut result);
        }
        result
    }
}

/// Joins the repository's corrections to the engine's finished call rows.
fn apply_corrections(ctx: &mut CtxHandle<'_>, result: &mut ProviderRunResult) {
    if let Err(error) = crate::corrections::apply(ctx.db, &ctx.loaded.root) {
        result.diagnostics.push(Diagnostic::error(
            "polint/internal",
            "<workspace>",
            TextRange::point(1, 1),
            format!("the corrected call rows are not valid: {error}"),
        ));
        return;
    }
    let Some(report) = ctx.db.corrections_report() else {
        return;
    };
    result.diagnostics.extend(report.diagnostics());
    let inputs = report.inputs();
    let inputs = inputs.iter().map(String::as_str).collect::<Vec<_>>();
    result.output_digest = result.output_digest.take().map(|digest| {
        let engine = digest.to_string();
        let mut parts = vec![engine.as_str()];
        parts.extend(inputs);
        Digest::from_parts(digest.kind, "call-corrections", &parts)
    });
}

pub(crate) struct DataFlowProvider;

impl Provider for DataFlowProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.data_flow")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let model_problems = load_ts_flow_models(&mut ctx);
        let graph = graph_data_flow_requested(&ctx.plan, ctx.db);
        let derivation = crate::analysis::data_flow::provider::derive_data_flow_with_cache_stats(
            ctx.db,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.semantic_mir"),
            ctx.dependency_digest("polint.cfg"),
            ctx.dependency_digest("polint.calls"),
            ctx.dependency_digest("polint.refined_calls"),
            ctx.dependency_digest("polint.direct_summaries"),
            ctx.dependency_digest("polint.type_value_alias"),
            ctx.dependency_digest("polint.entrypoints"),
            ctx.dependency_digest("polint.extensions"),
            graph,
        );
        let mut diagnostics = derivation.diagnostics;
        diagnostics.extend(
            model_problems
                .iter()
                .map(|problem| crate::flow_models::problem_diagnostic(problem)),
        );
        let output_digest = match (derivation.output_digest, ctx.db.ts_flow_models()) {
            (Some(digest), Some(models)) => Some(Digest::from_parts(
                digest.kind,
                "ts-flow-models",
                &[&digest.to_string(), &models.digest],
            )),
            (digest, _) => digest,
        };
        ProviderRunResult {
            counts: Default::default(),
            diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest,
            execution: derivation.execution,
        }
    }
}

/// Loads the TypeScript data-flow models when a rule reads data flow over such
/// files. Returns what could not be used and the Go models did not report.
#[cfg(feature = "lang-typescript")]
fn load_ts_flow_models(ctx: &mut CtxHandle<'_>) -> Vec<String> {
    let scanned = ctx
        .db
        .files()
        .iter()
        .any(|file| file.language.is_ts_family());
    if !scanned || !ctx.plan.requests_capability("dataflow") {
        return Vec::new();
    }
    let models = crate::ts::flow::load_flow_models(&ctx.loaded.root);
    let mut problems = models.problems.clone();
    if let Some(go) = ctx.db.go_flow_models() {
        problems.retain(|problem| !go.problems.contains(problem));
    }
    ctx.db.set_ts_flow_models(models);
    problems
}

#[cfg(not(feature = "lang-typescript"))]
fn load_ts_flow_models(_: &mut CtxHandle<'_>) -> Vec<String> {
    Vec::new()
}

pub(crate) struct EvidenceProvider;

impl Provider for EvidenceProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.evidence")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let mut ctx = CtxHandle::from_ctx(ctx);
        let input_snapshot = ctx.ensure_input_snapshot();
        let derivation = crate::analysis::evidence::provider::derive_evidence_with_cache_stats(
            ctx.db,
            &input_snapshot,
            self.manifest(),
            ctx.dependency_digest("polint.semantic_mir"),
            ctx.dependency_digest("polint.cfg"),
            ctx.dependency_digest("polint.calls"),
            ctx.dependency_digest("polint.refined_calls"),
            ctx.dependency_digest("polint.direct_summaries"),
            ctx.dependency_digest("polint.type_value_alias"),
            ctx.dependency_digest("polint.entrypoints"),
            ctx.dependency_digest("polint.extensions"),
            ctx.dependency_digest("polint.data_flow"),
        );
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

pub(crate) struct MetricsProvider;

impl Provider for MetricsProvider {
    fn manifest(&self) -> &'static ProviderManifest {
        manifest_by_id("polint.metrics")
    }

    fn run(&self, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
        let ctx = CtxHandle::from_ctx(ctx);
        let derivation = match crate::metrics::derive_requested_metrics_with_cache_stats(
            ctx.db,
            &ctx.plan,
            &ctx.cache,
            self.manifest(),
        ) {
            Ok(derivation) => derivation,
            Err(error) => {
                return ProviderRunResult {
                    counts: Default::default(),
                    diagnostics: vec![Diagnostic::error(
                        "internal/metrics",
                        "<workspace>",
                        TextRange::point(1, 1),
                        format!("metrics projection failed: {error}"),
                    )],
                    cache_stats: CacheStats::default(),
                    output_digest: None,
                    execution: crate::analysis_api::ProviderExecution::Failed {
                        stage: crate::analysis_api::ProviderFailureStage::Execution,
                        reason: crate::analysis_api::ProviderFailureReason::ExecutionFailed,
                    },
                };
            }
        };
        ProviderRunResult {
            counts: Default::default(),
            diagnostics: derivation.diagnostics,
            cache_stats: derivation.cache_stats,
            output_digest: derivation.output_digest,
            execution: derivation.execution,
        }
    }
}

/// Topological schedule of `PROVIDER_MANIFESTS` with ties broken by declaration index.
///
/// Edge: provider P depends on Q when any string in `P.inputs` appears in `Q.outputs`.
/// External inputs with no producer (e.g. `workspace_config`) create no edges.
///
/// Order is asserted against the declared manifest sequence; the kernel switches
/// execution onto this schedule once capability-closure gating replaces the
/// hand-rolled boolean pipeline flags.
pub(crate) fn scheduled_order() -> Vec<&'static str> {
    use std::cmp::Reverse;
    use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

    let manifests = provider_manifests();
    let n = manifests.len();

    let mut producers: BTreeMap<&'static str, Vec<usize>> = BTreeMap::new();
    for (index, manifest) in manifests.iter().enumerate() {
        for &output in manifest.outputs {
            producers.entry(output).or_default().push(index);
        }
    }

    let mut indegree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (index, manifest) in manifests.iter().enumerate() {
        let mut preds = BTreeSet::new();
        for &input in manifest.inputs {
            if let Some(qs) = producers.get(input) {
                for &q in qs {
                    if q != index {
                        preds.insert(q);
                    }
                }
            }
        }
        indegree[index] = preds.len();
        for &q in &preds {
            dependents[q].push(index);
        }
    }

    // Tie-break by manifest declaration index (not id/name).
    let mut ready: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
    for (index, &degree) in indegree.iter().enumerate() {
        if degree == 0 {
            ready.push(Reverse(index));
        }
    }

    let mut order = Vec::with_capacity(n);
    while let Some(Reverse(index)) = ready.pop() {
        order.push(manifests[index].id);
        for &dependent in &dependents[index] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.push(Reverse(dependent));
            }
        }
    }
    assert_eq!(
        order.len(),
        n,
        "provider DAG must be acyclic; scheduled {} of {n}",
        order.len()
    );
    order
}

pub(crate) fn run_named_provider(id: &str, ctx: &mut ProviderCtx<'_>) -> ProviderRunResult {
    match id {
        "polint.source" => SourceProvider.run(ctx),
        "polint.go.syntax" => GoSyntaxProvider.run(ctx),
        "polint.ts.syntax" => TsSyntaxProvider.run(ctx),
        "polint.module_graph" => ModuleGraphProvider.run(ctx),
        "polint.symbol_graph" => SymbolGraphProvider.run(ctx),
        "polint.module_topology" => ModuleTopologyProvider.run(ctx),
        "polint.semantic_mir" => SemanticMirProvider.run(ctx),
        "polint.cfg" => CfgProvider.run(ctx),
        "polint.calls" => CallsProvider.run(ctx),
        "polint.go.semantic" => GoSemanticProvider.run(ctx),
        "polint.ts.types" => TsTypesProvider.run(ctx),
        "polint.identity" => IdentityProvider.run(ctx),
        "polint.abstract_domains" => AbstractDomainsProvider.run(ctx),
        "polint.direct_summaries" => DirectSummariesProvider.run(ctx),
        "polint.entrypoints" => EntrypointsProvider.run(ctx),
        "polint.reachability" => ReachabilityProvider.run(ctx),
        "polint.extensions" => ExtensionsProvider.run(ctx),
        "polint.type_value_alias" => TypeValueAliasProvider.run(ctx),
        "polint.semantic_graph" => SemanticGraphProvider.run(ctx),
        "polint.solver" => SolverProvider.run(ctx),
        "polint.refined_calls" => RefinedCallsProvider.run(ctx),
        "polint.data_flow" => DataFlowProvider.run(ctx),
        "polint.evidence" => EvidenceProvider.run(ctx),
        "polint.metrics" => MetricsProvider.run(ctx),
        other => panic!("unknown provider id {other}"),
    }
}

/// Whether a plan reads call targets, which is when the Go semantic sidecar
/// computes the candidate callees of interface and function-value calls.
/// What `plan` asks the semantic sidecar for: the call graph for plans that read
/// call targets, and routes (with the repository's route models) for plans that
/// read routes.
pub(crate) fn go_semantic_request(
    plan: &crate::analysis_plan::AnalysisPlan,
    root: &std::path::Path,
) -> crate::go::semantic::provider::GoSemanticRequest {
    let routes = plan.requests_capability("routes");
    let dataflow = go_semantic_dataflow_requested(plan);
    let models = if routes {
        crate::go::route_models::load_repository_route_models(root)
    } else {
        crate::go::route_models::RepositoryRouteModels::default()
    };
    crate::go::semantic::provider::GoSemanticRequest {
        call_graph: go_semantic_call_graph_requested(plan),
        routes,
        route_models: models.json,
        route_model_problems: models.problems,
        dataflow,
        flow_models: dataflow
            .then(|| std::sync::Arc::new(crate::go::flow_models::load_flow_models(root))),
    }
}

pub(crate) fn go_semantic_call_graph_requested(plan: &crate::analysis_plan::AnalysisPlan) -> bool {
    plan.requests_any_capability(&["calls", "dataflow", "call_graph"])
}

/// Whether the semantic sidecar emits flow programs: for a plan that reads data
/// flow, whose Go queries the taint solver answers over them.
pub(crate) fn go_semantic_dataflow_requested(plan: &crate::analysis_plan::AnalysisPlan) -> bool {
    plan.requests_capability("dataflow")
}

/// Whether the run's deep capabilities reach past call resolution.
///
/// Control-flow guard queries read the CFG, its dominance relations and alias
/// answers, and data flow over the value-flow graph reads the summaries and the
/// domains they are built from. Call resolution reads none of these: its
/// queries walk call edges, and the only refinement the summaries add to a call
/// edge is a second copy of it. Neither do Go data-flow questions, which the
/// taint solver answers over the typed frontend's flow programs.
pub(crate) fn control_or_data_flow_requested(
    plan: &crate::analysis_plan::AnalysisPlan,
    db: &AnalysisDb,
) -> bool {
    plan.requests_capability("control_flow") || graph_data_flow_requested(plan, db)
}

/// Whether the run's data-flow questions read the value-flow graph: a plan that
/// reads data flow over sources in a language other than Go.
pub(crate) fn graph_data_flow_requested(
    plan: &crate::analysis_plan::AnalysisPlan,
    db: &AnalysisDb,
) -> bool {
    (plan.requests_capability("dataflow") || plan.requests_capability("evidence"))
        && db
            .files()
            .iter()
            .any(|file| file.language != crate::core::Language::Go)
}

/// Whether the CFG lowers Go bodies: always for control flow and for data flow
/// over the value-flow graph, for an explicit request for per-point domain
/// states, which are computed over the CFG, and for call resolution only when
/// no typed Go call facts answer it (see [`go_points_to_requested`]).
pub(crate) fn go_control_flow_requested(
    plan: &crate::analysis_plan::AnalysisPlan,
    db: &AnalysisDb,
) -> bool {
    control_or_data_flow_requested(plan, db)
        || plan.requests_per_point_domain_facts()
        || db.go_semantic_callsites().is_empty()
}

/// Whether a run derives Go points-to facts: the type, value and alias facts of
/// Go places, the Go part of the semantic graph, and the Go RTA edges.
///
/// Control-flow guard checks read alias answers and data flow reads the value
/// graph, so plans asking for either always derive them. A plan that asks only
/// for call resolution reads them only as refinements of call targets, and the
/// typed call layer already answers every Go call site it joins — static
/// callees exactly, dynamic ones by variable-type analysis or the class
/// hierarchy — so on such a plan the points-to tiers would only re-label its
/// targets. They remain the fallback when the typed layer produced nothing.
pub(crate) fn go_points_to_requested(
    plan: &crate::analysis_plan::AnalysisPlan,
    db: &AnalysisDb,
) -> bool {
    control_or_data_flow_requested(plan, db) || db.go_semantic_callsites().is_empty()
}

/// Whether the scan has Go sources but the typed Go frontend loaded no package
/// for them, which is what happens when no `go.mod` module root covers them.
/// The frontend then succeeds with no rows, and a type question answered from
/// those rows would read "no such field" where the truth is "not analyzed".
/// Whether `capability` is answered from the typed Go frontend alone, so it is
/// unavailable when that frontend loaded no package.
pub(crate) fn reads_typed_go_frontend(capability: &str) -> bool {
    matches!(capability, "go_types" | "routes")
}

/// Whether `capability` has nothing to answer it when the typed Go frontend
/// loaded no package: the capabilities answered from that frontend alone, and
/// data flow on a scan of Go sources only, whose questions the taint solver
/// answers over the frontend's flow programs. A scan with other languages still
/// builds the value-flow graph, which answers `forbidden` for every file, so
/// data flow stays available there and `flows` reports the missing program as
/// an unknown instead.
pub(crate) fn unanswerable_without_typed_go_frontend(
    capability: &str,
    plan: &crate::analysis_plan::AnalysisPlan,
    db: &AnalysisDb,
) -> bool {
    reads_typed_go_frontend(capability)
        || (capability == "dataflow" && !graph_data_flow_requested(plan, db))
}

pub(crate) fn go_types_unloaded(db: &AnalysisDb) -> bool {
    db.go_semantic_packages().is_empty()
        && db
            .files()
            .iter()
            .any(|file| file.language == crate::core::Language::Go)
}

/// Providers enabled for an empty non-rule-check kernel run (for example,
/// diagnostic-only workspace checks with no configured rule pack).
const EMPTY_PLAN_BASELINE_SEEDS: &[&str] = &[
    "polint.module_graph",
    "polint.symbol_graph",
    "polint.metrics",
];

/// Seeds that pull the deep semantic/CFG/refinement stack through dependency closure.
const DEEP_PROVIDER_SEEDS: &[&str] = &[
    "polint.calls",
    "polint.direct_summaries",
    "polint.reachability",
    "polint.refined_calls",
    "polint.solver",
];

const DATAFLOW_PROVIDER_SEEDS: &[&str] = &[
    "polint.calls",
    "polint.direct_summaries",
    "polint.reachability",
    "polint.refined_calls",
    "polint.solver",
    "polint.data_flow",
];

const EVIDENCE_PROVIDER_SEEDS: &[&str] = &[
    "polint.calls",
    "polint.direct_summaries",
    "polint.reachability",
    "polint.refined_calls",
    "polint.solver",
    "polint.data_flow",
    "polint.evidence",
];

pub(crate) fn seed_providers_for_demand(demand: FactDemand) -> &'static [&'static str] {
    match demand {
        FactDemand::SourceFiles | FactDemand::ChangedFiles => &["polint.source"],
        FactDemand::Packages
        | FactDemand::GoTypeDecls
        | FactDemand::GoTests
        | FactDemand::BranchObligations => &["polint.go.syntax"],
        FactDemand::TsComponents | FactDemand::TsClasses | FactDemand::JsxAttributes => {
            &["polint.ts.syntax"]
        }
        FactDemand::Functions
        | FactDemand::Imports
        | FactDemand::StringLiterals
        | FactDemand::Events => &["polint.go.syntax", "polint.ts.syntax"],
        FactDemand::CoarseSyntax => &["polint.source", "polint.go.syntax", "polint.ts.syntax"],
        FactDemand::FileMetrics | FactDemand::FunctionMetrics | FactDemand::ComplexityMetrics => {
            &["polint.metrics"]
        }
        FactDemand::ResolvedImports | FactDemand::ModuleGraph => &["polint.module_graph"],
        FactDemand::Symbols | FactDemand::References => &["polint.symbol_graph"],
        FactDemand::Calls | FactDemand::ControlFlow | FactDemand::CallGraph => DEEP_PROVIDER_SEEDS,
        FactDemand::GoTypes | FactDemand::Routes => &["polint.go.semantic"],
        FactDemand::DataFlow => DATAFLOW_PROVIDER_SEEDS,
        FactDemand::Evidence => EVIDENCE_PROVIDER_SEEDS,
    }
}

/// Provider set derived by seeding from canonical fact demands and closing over
/// manifest dependency edges (input fact produced by provider).
pub(crate) fn providers_enabled_by_demand(
    demands: &BTreeSet<FactDemand>,
) -> BTreeSet<&'static str> {
    let mut seeds = BTreeSet::new();
    for &demand in demands {
        seeds.extend(seed_providers_for_demand(demand).iter().copied());
    }
    providers_closure_from_seeds(seeds)
}

/// Provider set for an isolated TS/JS package-graph export build: the subset of
/// the `call_graph` capability closure needed to produce `polint.semantic_graph`
/// and capture pre-projection value flows, stopping before `polint.solver` and
/// downstream refinement providers so export performs one standalone solve.
#[cfg(feature = "lang-typescript")]
pub(crate) fn providers_enabled_for_isolated_ts_package_build(
    last: &'static str,
) -> BTreeSet<&'static str> {
    let call_graph_plan = AnalysisPlan::from_capability_names(&["call_graph"]);
    let call_graph_enabled = providers_enabled_by_demand(&call_graph_plan.active_demand());
    let mut enabled = BTreeSet::new();
    for provider_id in scheduled_order() {
        if provider_id != "polint.ts.types" && call_graph_enabled.contains(provider_id) {
            enabled.insert(provider_id);
        }
        if provider_id == last {
            break;
        }
    }
    enabled
}

/// Provider set for an empty non-rule-check kernel run, preserving the
/// diagnostic-only baseline when no rule pack is configured.
pub(crate) fn providers_enabled_for_empty_plan() -> BTreeSet<&'static str> {
    providers_closure_from_seeds(EMPTY_PLAN_BASELINE_SEEDS.iter().copied().collect())
}

/// The providers `requested` capability names require: their canonical seeds
/// and transitive manifest dependencies, without any unconditional baseline.
pub(crate) fn providers_required_by_capabilities(
    requested: &BTreeSet<&str>,
) -> BTreeSet<&'static str> {
    let demands = requested
        .iter()
        .filter_map(|capability| crate::analysis_plan::fact_demand_for_capability_name(capability))
        .collect::<BTreeSet<_>>();
    providers_enabled_by_demand(&demands)
}

fn providers_closure_from_seeds(seeds: BTreeSet<&'static str>) -> BTreeSet<&'static str> {
    use std::collections::VecDeque;

    let manifests = provider_manifests();
    let mut producers: BTreeMap<&str, Vec<&'static str>> = BTreeMap::new();
    for manifest in manifests {
        for &output in manifest.outputs {
            producers.entry(output).or_default().push(manifest.id);
        }
    }

    let mut enabled = seeds.clone();
    let mut queue: VecDeque<&'static str> = seeds.into_iter().collect();
    while let Some(provider_id) = queue.pop_front() {
        let Some(manifest) = manifests.iter().find(|manifest| manifest.id == provider_id) else {
            continue;
        };
        for &input in manifest.inputs {
            let Some(producers_for_input) = producers.get(input) else {
                continue;
            };
            for &producer in producers_for_input {
                if enabled.insert(producer) {
                    queue.push_back(producer);
                }
            }
        }
    }
    enabled
}

/// Topological provider order restricted to `enabled`.
pub(crate) fn scheduled_order_for_enabled(enabled: &BTreeSet<&'static str>) -> Vec<&'static str> {
    scheduled_order()
        .into_iter()
        .filter(|id| enabled.contains(id))
        .collect()
}

/// Topological provider order restricted to the closure for `demands`.
#[cfg(test)]
pub(crate) fn scheduled_order_for_demand(demands: &BTreeSet<FactDemand>) -> Vec<&'static str> {
    let enabled = providers_enabled_by_demand(demands);
    scheduled_order_for_enabled(&enabled)
}

pub(crate) fn provider_manifests() -> &'static [ProviderManifest] {
    PROVIDER_MANIFESTS
}

#[cfg(test)]
pub(crate) fn provider_order_for_test() -> Vec<&'static str> {
    provider_manifests()
        .iter()
        .map(|manifest| manifest.id)
        .collect()
}

#[cfg(test)]
pub(crate) fn provider_order_report_for_test() -> Vec<ProviderOrderRow> {
    provider_manifests()
        .iter()
        .map(|manifest| ProviderOrderRow {
            id: manifest.id,
            kind: provider_kind_label(manifest.kind),
            language_scope: manifest.language_scope_label(),
            inputs: manifest.inputs.to_vec(),
            outputs: manifest.outputs.to_vec(),
        })
        .collect()
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderOrderRow {
    pub(crate) id: &'static str,
    pub(crate) kind: &'static str,
    pub(crate) language_scope: &'static str,
    pub(crate) inputs: Vec<&'static str>,
    pub(crate) outputs: Vec<&'static str>,
}

#[cfg(test)]
fn provider_kind_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::SourceDiscovery => "source_discovery",
        ProviderKind::LanguageSyntax => "language_syntax",
        ProviderKind::WholeRepoDerived => "whole_repo_derived",
        ProviderKind::MetricsDerived => "metrics_derived",
    }
}

const SOURCE_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "source-files-1",
    version: 1,
}];

const GO_SYNTAX_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "go-facts-v2",
    version: 2,
}];

const TS_SYNTAX_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "ts-facts-v5",
    version: 5,
}];

const MODULE_GRAPH_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "module-graph-facts-2",
    version: 2,
}];

const SYMBOL_GRAPH_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "symbol-graph-facts-4",
    version: 4,
}];

const MODULE_TOPOLOGY_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "module-topology-facts-1",
    version: 1,
}];

const SEMANTIC_MIR_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "semantic-mir-facts-1",
    version: 1,
}];

const CFG_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "cfg-facts-1",
    version: 1,
}];

const CALLS_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "calls-facts-1",
    version: 1,
}];

const GO_SEMANTIC_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::go::semantic::cache_key::GO_SEMANTIC_SCHEMA_LABEL,
    version: 1,
}];

const TS_TYPES_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::ts::types::cache_key::TS_TYPES_SCHEMA_LABEL,
    version: 1,
}];

const IDENTITY_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::identity::cache_key::IDENTITY_SCHEMA_LABEL,
    version: 1,
}];

const ABSTRACT_DOMAINS_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "abstract-domain-facts-1",
    version: 1,
}];

const DIRECT_SUMMARIES_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::summaries::cache_key::DIRECT_SUMMARIES_SCHEMA_LABEL,
    version: 1,
}];

const ENTRYPOINTS_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "entrypoints-facts-1",
    version: 1,
}];

const REACHABILITY_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::reachability::cache_key::REACHABILITY_SCHEMA_LABEL,
    version: 1,
}];

const TYPE_VALUE_ALIAS_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::types::cache_key::TYPE_VALUE_ALIAS_SCHEMA_LABEL,
    version: 1,
}];

const SEMANTIC_GRAPH_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::semantic_graph::cache_key::SEMANTIC_GRAPH_SCHEMA_LABEL,
    version: 2,
}];

const SOLVER_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::solver::cache_key::SOLVER_SCHEMA_LABEL,
    version: 1,
}];

const REFINED_CALLS_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::refined_calls::cache_key::REFINED_CALLS_SCHEMA_LABEL,
    version: 1,
}];

const DATA_FLOW_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::data_flow::cache_key::DATA_FLOW_SCHEMA_LABEL,
    version: 1,
}];

const EVIDENCE_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::evidence::cache_key::EVIDENCE_SCHEMA_LABEL,
    version: 1,
}];

const EXTENSIONS_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: crate::analysis::extensions::EXTENSION_FACTS_SCHEMA_LABEL,
    version: 1,
}];

const METRICS_SCHEMA: &[SchemaVersion] = &[SchemaVersion {
    name: "metrics-facts-1",
    version: 1,
}];

const PROVIDER_MANIFESTS: &[ProviderManifest] = &[
    ProviderManifest {
        id: "polint.source",
        kind: ProviderKind::SourceDiscovery,
        inputs: &["workspace_config", "file_discovery"],
        outputs: &["source_files"],
        language_ids: crate::frontend::LANGUAGE_IDS_NONE,
        cache_policy: CachePolicy::NoCache,
        schema_versions: SOURCE_SCHEMA,
        precision_ceiling: PrecisionCeiling::Exact,
    },
    ProviderManifest {
        id: "polint.go.syntax",
        kind: ProviderKind::LanguageSyntax,
        inputs: &["source_files"],
        outputs: &[
            "packages",
            "functions",
            "imports",
            "go_tests",
            "branch_obligations",
            "string_literals",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO,
        cache_policy: CachePolicy::ExistingFileFactCache {
            schema: "go-facts-v2",
        },
        schema_versions: GO_SYNTAX_SCHEMA,
        precision_ceiling: PrecisionCeiling::Syntax,
    },
    ProviderManifest {
        id: "polint.ts.syntax",
        kind: ProviderKind::LanguageSyntax,
        inputs: &["source_files"],
        outputs: &[
            "functions",
            "imports",
            "ts_components",
            "ts_classes",
            "string_literals",
            "jsx_attributes",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_TS,
        cache_policy: CachePolicy::ExistingFileFactCache {
            schema: "ts-facts-v5",
        },
        schema_versions: TS_SYNTAX_SCHEMA,
        precision_ceiling: PrecisionCeiling::Syntax,
    },
    ProviderManifest {
        id: "polint.module_graph",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &["source_files", "packages", "imports"],
        outputs: &[
            "resolved_imports",
            "module_nodes",
            "module_edges",
            "workspace_roots",
            "topology_packages",
            "source_sets",
            "dependency_requirements",
            "resolved_dependency_edges",
            "repo_topology_overlays",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: MODULE_GRAPH_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.symbol_graph",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "packages",
            "imports",
            "resolved_imports",
            "module_nodes",
            "module_edges",
            "functions",
        ],
        outputs: &[
            "symbols",
            "definitions",
            "references",
            "scopes",
            "semantic_imports",
            "exports",
            "aliases",
            "resolution_facts",
            "generated_symbols",
            "stable_exports",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: SYMBOL_GRAPH_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.module_topology",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "imports",
            "resolved_imports",
            "module_nodes",
            "module_edges",
            "workspace_roots",
            "topology_packages",
            "source_sets",
            "dependency_requirements",
            "resolved_dependency_edges",
            "semantic_imports",
        ],
        outputs: &["import_to_package_edges"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: MODULE_TOPOLOGY_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.semantic_mir",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "symbols",
            "references",
            "scopes",
            "semantic_imports",
            "import_to_package_edges",
        ],
        outputs: &[
            "mir_bodies",
            "mir_operations",
            "places",
            "unsupported_semantics",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: SEMANTIC_MIR_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.go.semantic",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "packages",
            "functions",
            "go.module_roots",
            "go.package_patterns",
            "go.build_tags",
            "go.include_tests",
            "go.offline",
        ],
        outputs: &[
            "go_semantic_packages",
            "go_semantic_functions",
            "go_semantic_callsites",
            "go_semantic_method_sets",
            "go_semantic_address_taken",
            "go_semantic_instantiated_types",
            "go_semantic_dynamic_dispatch",
            "go_semantic_rta_edges",
            "go_semantic_package_errors",
            "go_semantic_call_edges",
            "go_semantic_interfaces",
            "go_semantic_implements",
            "go_semantic_instantiations",
            "go_semantic_conversions",
            "go_semantic_builtin_calls",
            "go_semantic_fields",
            "go_semantic_params",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: GO_SEMANTIC_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.cfg",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "mir_bodies",
            "mir_operations",
            "places",
            "unsupported_semantics",
        ],
        outputs: &[
            "cfg_functions",
            "cfg_nodes",
            "basic_blocks",
            "cfg_edges",
            "cfg_reachability",
            "cfg_dominators",
            "cfg_postdominators",
            "cfg_control_dependence",
            "unsupported_control_flow",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: CFG_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.calls",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "symbols",
            "references",
            "semantic_imports",
            "unsupported_semantics",
            "resolved_imports",
            "import_to_package_edges",
            "mir_bodies",
            "mir_operations",
            "places",
            "cfg_functions",
            "cfg_edges",
            "go_semantic_functions",
            "go_semantic_callsites",
            "go_semantic_call_edges",
            "go_semantic_conversions",
            "go_semantic_builtin_calls",
        ],
        outputs: &["call_sites", "call_targets", "unresolved_calls"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: CALLS_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.ts.types",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "call_sites",
            "ts.type_sidecar",
            "ts.type_projects",
            "ts.typescript_path",
            "ts.type_timeout_ms",
        ],
        outputs: &[
            "ts_type_projects",
            "ts_type_callables",
            "ts_type_callsites",
            "ts_type_callees",
            "ts_type_receivers",
            "ts_type_file_densities",
            "ts_type_project_errors",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: TS_TYPES_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.identity",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "call_sites",
            "call_targets",
            "unresolved_calls",
            "go_semantic_packages",
        ],
        outputs: &["identity_records"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: IDENTITY_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.abstract_domains",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "mir_bodies",
            "mir_operations",
            "places",
            "unsupported_semantics",
            "cfg_functions",
            "basic_blocks",
            "cfg_edges",
            "call_sites",
            "call_targets",
            "unresolved_calls",
        ],
        outputs: &["domain_observations", "domain_events"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: ABSTRACT_DOMAINS_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.direct_summaries",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "mir_bodies",
            "mir_operations",
            "places",
            "unsupported_semantics",
            "cfg_functions",
            "basic_blocks",
            "cfg_edges",
            "call_sites",
            "call_targets",
            "unresolved_calls",
            "domain_observations",
            "domain_events",
        ],
        outputs: &[
            "summary_control",
            "summary_call",
            "summary_memory",
            "summary_tito",
            "summary_events",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: DIRECT_SUMMARIES_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.entrypoints",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "symbols",
            "references",
            "semantic_imports",
            "resolved_imports",
            "import_to_package_edges",
            "mir_bodies",
            "mir_operations",
            "places",
            "call_sites",
            "call_targets",
            "unresolved_calls",
        ],
        outputs: &[
            "entrypoints",
            "trust_boundaries",
            "dispatch_edges",
            "unresolved_framework",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: ENTRYPOINTS_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.reachability",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "symbols",
            "references",
            "call_sites",
            "call_targets",
            "unresolved_calls",
            "entrypoints",
            "identity_records",
            "exports",
        ],
        outputs: &["reachability_roots", "call_reachability"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: REACHABILITY_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.extensions",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "symbols",
            "references",
            "entrypoints",
            "trust_boundaries",
            "dispatch_edges",
            "unresolved_framework",
            "extension.providers",
        ],
        outputs: &["extension_facts", "extension_rejections"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: EXTENSIONS_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.type_value_alias",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "symbols",
            "references",
            "semantic_imports",
            "resolved_imports",
            "import_to_package_edges",
            "mir_bodies",
            "mir_operations",
            "places",
            "cfg_functions",
            "basic_blocks",
            "cfg_edges",
            "call_sites",
            "call_targets",
            "unresolved_calls",
            "domain_observations",
            "domain_events",
            "summary_control",
            "summary_call",
            "summary_memory",
            "summary_tito",
            "entrypoints",
            "trust_boundaries",
            "dispatch_edges",
            "unresolved_framework",
            "extension_facts",
            "extension_rejections",
        ],
        outputs: &[
            "type_facts",
            "narrowed_type_facts",
            "value_facts",
            "allocation_tokens",
            "access_paths",
            "points_to_constraints",
            "points_to_sets",
            "alias_answers",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: TYPE_VALUE_ALIAS_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.semantic_graph",
        kind: ProviderKind::WholeRepoDerived,
        // Fact families `build_semantic_graph` ACTUALLY reads today (kept in lockstep
        // with the projection so the declared read-set never overstates consumption):
        // source/import/module rows used by TS direct bindings, functions/packages
        // (syntax), scopes (symbol graph), call sites (calls), value facts
        // (type/value/alias), MIR places (semantic MIR), Go semantic rows, repo-local
        // adaptation model files, and the private TS object-model rows refreshed
        // inside the semantic-graph provider. The producer/current-row digest of
        // each is folded into the provider output digest in
        // `semantic_graph::provider::semantic_graph_output_digest` (D-17).
        //
        // SC3 inputs with NO producer yet are intentionally ABSENT until their
        // producer lands (not silently dropped): CFG / summaries. When
        // the projection begins reading a new family, add it here AND fold its
        // producer digest in the same change.
        inputs: &[
            "source_files",
            "functions",
            "packages",
            "imports",
            "resolved_imports",
            "module_nodes",
            "scopes",
            "call_sites",
            "value_facts",
            "places",
            "go_semantic_functions",
            "go_semantic_callsites",
            "ts_object_allocations",
            "ts_property_writes",
            "ts_property_reads",
            "ts_receiver_bindings",
            "ts_prototype_links",
            "adaptation_model_files",
            "adaptation_model_budget",
        ],
        outputs: &[
            "ts_object_allocations",
            "ts_property_writes",
            "ts_property_reads",
            "ts_receiver_bindings",
            "ts_prototype_links",
            "semantic_nodes",
            "semantic_edges",
            "semantic_constraints",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: SEMANTIC_GRAPH_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        // polint.solver runs AFTER polint.semantic_graph and BEFORE
        // polint.refined_calls (D-13). It consumes the unified
        // semantic-graph constraint vocabulary (`semantic_constraints`) and emits
        // derived edges with provenance. Its output digest folds the consumed
        // upstream provider digests (`polint.semantic_graph`, `polint.type_value_alias`,
        // and `polint.go.semantic`) plus the SolverBudget (D-15); those digest-only
        // dependencies are not declared here as direct fact reads. The provider
        // auto-enrolls in the determinism gate (D-14).
        id: "polint.solver",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "source_files",
            "functions",
            "call_sites",
            "imports",
            "resolved_imports",
            "module_nodes",
            "reachability_roots",
            "semantic_constraints",
            "semantic_nodes",
            "go_semantic_functions",
            "go_semantic_callsites",
            "go_semantic_method_sets",
            "go_semantic_address_taken",
            "go_semantic_instantiated_types",
            "go_semantic_dynamic_dispatch",
            "ts_object_allocations",
            "ts_property_writes",
            "ts_property_reads",
            "ts_receiver_bindings",
            "ts_prototype_links",
        ],
        outputs: &[
            "solver_derived_edges",
            "solver_budget_status",
            "solver_budget_reasons",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: SOLVER_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.refined_calls",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "call_sites",
            "call_targets",
            "unresolved_calls",
            "functions",
            "symbols",
            "entrypoints",
            "dispatch_edges",
            "summary_call",
            "summary_events",
            "type_facts",
            "value_facts",
            "allocation_tokens",
            "points_to_sets",
            "alias_answers",
            "extension_facts",
            "semantic_nodes",
            "semantic_constraints",
            "go_semantic_functions",
            "go_semantic_callsites",
            "ts_type_callsites",
            "ts_type_callees",
            "ts_type_receivers",
            "ts_type_file_densities",
            "solver_derived_edges",
        ],
        outputs: &["refined_call_edges"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: REFINED_CALLS_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.data_flow",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "mir_bodies",
            "mir_operations",
            "places",
            "cfg_functions",
            "cfg_nodes",
            "cfg_edges",
            "call_sites",
            "call_targets",
            "refined_call_edges",
            "summary_tito",
            "summary_events",
            "type_facts",
            "value_facts",
            "access_paths",
            "points_to_sets",
            "alias_answers",
            "entrypoints",
            "trust_boundaries",
            "extension_facts",
        ],
        outputs: &[
            "data_flow_nodes",
            "data_flow_edges",
            "data_flow_models",
            "data_flow_budgets",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: DATA_FLOW_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.evidence",
        kind: ProviderKind::WholeRepoDerived,
        inputs: &[
            "mir_bodies",
            "mir_operations",
            "places",
            "cfg_functions",
            "cfg_nodes",
            "cfg_edges",
            "cfg_control_dependence",
            "call_sites",
            "call_targets",
            "unresolved_calls",
            "refined_call_edges",
            "summary_tito",
            "summary_events",
            "type_facts",
            "value_facts",
            "access_paths",
            "points_to_sets",
            "alias_answers",
            "entrypoints",
            "trust_boundaries",
            "dispatch_edges",
            "extension_facts",
            "data_flow_nodes",
            "data_flow_edges",
            "data_flow_models",
            "data_flow_budgets",
        ],
        outputs: &[
            "evidence_nodes",
            "evidence_edges",
            "evidence_bundles",
            "evidence_paths",
            "evidence_slices",
            "evidence_unknowns",
            "evidence_omitted_regions",
            "evidence_replay_keys",
        ],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: EVIDENCE_SCHEMA,
        precision_ceiling: PrecisionCeiling::SetupAware,
    },
    ProviderManifest {
        id: "polint.metrics",
        kind: ProviderKind::MetricsDerived,
        inputs: &["source_files", "functions"],
        outputs: &["file_metrics", "function_metrics", "complexity_metrics"],
        language_ids: crate::frontend::LANGUAGE_IDS_GO_AND_TS,
        cache_policy: CachePolicy::InMemoryDerived,
        schema_versions: METRICS_SCHEMA,
        precision_ceiling: PrecisionCeiling::Syntax,
    },
];

/// Maps a provider manifest input label to the syntax restore mask bit(s) it
/// requires, or `None` when the label names a non-syntax input.
pub(crate) fn syntax_restore_mask_for_manifest_input(
    input: &str,
) -> Option<crate::analysis_plan::SyntaxRestoreMask> {
    use crate::analysis_plan::SyntaxRestoreMask;

    match input {
        "packages" => Some(SyntaxRestoreMask::PACKAGES),
        "functions" => Some(SyntaxRestoreMask::FUNCTIONS),
        "imports" => Some(SyntaxRestoreMask::IMPORTS),
        "branch_obligations" => Some(SyntaxRestoreMask::BRANCHES),
        "go_tests" => Some(SyntaxRestoreMask::TESTS),
        "coverage" => Some(SyntaxRestoreMask::COVERAGE),
        "ts_components" => Some(SyntaxRestoreMask::TS_COMPONENTS),
        "ts_classes" => Some(SyntaxRestoreMask::TS_CLASSES),
        "string_literals" => Some(SyntaxRestoreMask::STRING_LITERALS),
        "jsx_attributes" => Some(SyntaxRestoreMask::JSX_ATTRIBUTES),
        "go_type_decls" => Some(SyntaxRestoreMask::GO_TYPES),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    #[test]
    fn go_syntax_manifest_declares_all_owned_outputs() {
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.go.syntax")
            .unwrap();
        assert_eq!(
            manifest.outputs,
            [
                "packages",
                "functions",
                "imports",
                "go_tests",
                "branch_obligations",
                "string_literals",
            ]
        );
        assert_eq!(
            manifest.language_ids,
            &[crate::internal_core::LanguageId::GO]
        );
        assert_eq!(
            manifest.cache_policy,
            CachePolicy::ExistingFileFactCache {
                schema: "go-facts-v2"
            }
        );
        assert_eq!(manifest.schema_versions, GO_SYNTAX_SCHEMA);
        assert_eq!(manifest.precision_ceiling, PrecisionCeiling::Syntax);
    }

    #[test]
    fn provider_manifests_have_required_metadata() {
        for manifest in provider_manifests() {
            assert!(!manifest.id.is_empty());
            assert!(
                !manifest.inputs.is_empty()
                    || matches!(manifest.kind, ProviderKind::SourceDiscovery)
            );
            assert!(!manifest.outputs.is_empty());
            assert!(!manifest.schema_versions.is_empty());
            let _language_ids = manifest.language_ids;
            let _cache_policy = manifest.cache_policy;
            let _precision_ceiling = manifest.precision_ceiling;
        }
    }

    #[test]
    fn topological_order_matches_declared_manifest_order() {
        let scheduled = scheduled_order();
        let declared: Vec<&str> = provider_manifests().iter().map(|m| m.id).collect();
        assert_eq!(
            scheduled, declared,
            "DAG topo (manifest-index tie-break) must reproduce PROVIDER_MANIFESTS order"
        );
    }

    #[test]
    fn demand_closure_is_exact_self_contained_and_topologically_ordered() {
        let full_order = scheduled_order();
        let rank_by_id: BTreeMap<&str, usize> = full_order
            .iter()
            .enumerate()
            .map(|(index, id)| (*id, index))
            .collect();
        let manifests_by_id: BTreeMap<&str, &ProviderManifest> = provider_manifests()
            .iter()
            .map(|manifest| (manifest.id, manifest))
            .collect();
        let mut producers_by_fact: BTreeMap<&str, Vec<&'static str>> = BTreeMap::new();
        for manifest in provider_manifests() {
            for &output in manifest.outputs {
                producers_by_fact
                    .entry(output)
                    .or_default()
                    .push(manifest.id);
            }
        }

        let assert_valid_demand_set = |label: &str, demands: &BTreeSet<FactDemand>| {
            let enabled = providers_enabled_by_demand(demands);
            let ordered = scheduled_order_for_demand(demands);
            let ordered_set: BTreeSet<&str> = ordered.iter().copied().collect();
            assert_eq!(ordered_set, enabled, "scheduled set mismatch for {label}");
            assert_eq!(
                ordered.len(),
                enabled.len(),
                "duplicate provider in schedule for {label}"
            );
            for window in ordered.windows(2) {
                assert!(
                    rank_by_id[window[0]] < rank_by_id[window[1]],
                    "manifest order violated for {label}"
                );
            }
            for &provider_id in &enabled {
                for &dep in crate::analysis_kernel::outcome::hard_dependencies(provider_id) {
                    assert!(
                        enabled.contains(dep),
                        "hard dependency {dep} missing for {provider_id} in {label}"
                    );
                    assert!(
                        rank_by_id[dep] < rank_by_id[provider_id],
                        "hard dependency {dep} scheduled after {provider_id} in {label}"
                    );
                }
                let manifest = manifests_by_id[provider_id];
                for &input in manifest.inputs {
                    if let Some(producers) = producers_by_fact.get(input) {
                        for &producer in producers {
                            if producer != provider_id {
                                assert!(
                                    enabled.contains(producer),
                                    "manifest producer {producer} for {input} missing for {provider_id} in {label}"
                                );
                                assert!(
                                    rank_by_id[producer] < rank_by_id[provider_id],
                                    "manifest producer {producer} scheduled after {provider_id} in {label}"
                                );
                            }
                        }
                    }
                }
            }
        };

        assert!(providers_enabled_by_demand(&BTreeSet::new()).is_empty());

        for &demand in &FactDemand::ALL {
            let single = BTreeSet::from([demand]);
            assert_valid_demand_set(demand.label(), &single);
        }

        let expected_single: &[(FactDemand, &[&str])] = &[
            (FactDemand::SourceFiles, &["polint.source"]),
            (FactDemand::ChangedFiles, &["polint.source"]),
            (FactDemand::Packages, &["polint.source", "polint.go.syntax"]),
            (
                FactDemand::GoTypeDecls,
                &["polint.source", "polint.go.syntax"],
            ),
            (FactDemand::GoTests, &["polint.source", "polint.go.syntax"]),
            (
                FactDemand::BranchObligations,
                &["polint.source", "polint.go.syntax"],
            ),
            (
                FactDemand::TsComponents,
                &["polint.source", "polint.ts.syntax"],
            ),
            (
                FactDemand::TsClasses,
                &["polint.source", "polint.ts.syntax"],
            ),
            (
                FactDemand::JsxAttributes,
                &["polint.source", "polint.ts.syntax"],
            ),
            (
                FactDemand::Functions,
                &["polint.source", "polint.go.syntax", "polint.ts.syntax"],
            ),
            (
                FactDemand::Imports,
                &["polint.source", "polint.go.syntax", "polint.ts.syntax"],
            ),
            (
                FactDemand::StringLiterals,
                &["polint.source", "polint.go.syntax", "polint.ts.syntax"],
            ),
            (
                FactDemand::Events,
                &["polint.source", "polint.go.syntax", "polint.ts.syntax"],
            ),
            (
                FactDemand::CoarseSyntax,
                &["polint.source", "polint.go.syntax", "polint.ts.syntax"],
            ),
            (
                FactDemand::FileMetrics,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.metrics",
                ],
            ),
            (
                FactDemand::FunctionMetrics,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.metrics",
                ],
            ),
            (
                FactDemand::ComplexityMetrics,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.metrics",
                ],
            ),
            (
                FactDemand::ResolvedImports,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.module_graph",
                ],
            ),
            (
                FactDemand::ModuleGraph,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.module_graph",
                ],
            ),
            (
                FactDemand::Symbols,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.module_graph",
                    "polint.symbol_graph",
                ],
            ),
            (
                FactDemand::References,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.module_graph",
                    "polint.symbol_graph",
                ],
            ),
            (
                FactDemand::GoTypes,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.go.semantic",
                ],
            ),
            (
                FactDemand::Routes,
                &[
                    "polint.source",
                    "polint.go.syntax",
                    "polint.ts.syntax",
                    "polint.go.semantic",
                ],
            ),
        ];
        for (demand, expected) in expected_single {
            let actual = scheduled_order_for_demand(&BTreeSet::from([*demand]));
            assert_eq!(actual, *expected, "exact schedule for {}", demand.label());
        }

        // Exhaustive subset sweep over representative demands across all tiers.
        let sample = [
            FactDemand::SourceFiles,
            FactDemand::Packages,
            FactDemand::TsComponents,
            FactDemand::Imports,
            FactDemand::FileMetrics,
            FactDemand::ModuleGraph,
            FactDemand::Symbols,
            FactDemand::GoTypes,
            FactDemand::Calls,
            FactDemand::DataFlow,
            FactDemand::Evidence,
        ];
        for mask in 0..(1usize << sample.len()) {
            let subset: BTreeSet<FactDemand> = sample
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1usize << index) != 0)
                .map(|(_, demand)| *demand)
                .collect();
            let union_of_singles: BTreeSet<&'static str> = subset
                .iter()
                .flat_map(|demand| providers_enabled_by_demand(&BTreeSet::from([*demand])))
                .collect();
            assert_eq!(
                providers_enabled_by_demand(&subset),
                union_of_singles,
                "closure must distribute over demand union"
            );
            assert_valid_demand_set("subset", &subset);
        }
    }

    #[test]
    fn v13_cache_dependency_ledger_matches_provider_manifest_inputs() {
        for dependency in crate::analysis_neutral::cache_key::v13_cache_dependency_ledger() {
            let manifest = provider_manifests()
                .iter()
                .find(|manifest| manifest.id == dependency.provider_id)
                .unwrap_or_else(|| {
                    panic!(
                        "V13 cache dependency provider is not registered: {}",
                        dependency.provider_id
                    )
                });

            let manifest_inputs = manifest.inputs.iter().copied().collect::<BTreeSet<_>>();
            let ledger_inputs = dependency
                .manifest_inputs
                .iter()
                .copied()
                .collect::<BTreeSet<_>>();
            assert_eq!(
                ledger_inputs, manifest_inputs,
                "V13 cache dependency ledger drift for {}",
                manifest.id
            );
        }
    }

    #[test]
    fn provider_order_matches_behavior_preserving_kernel_sequence() {
        assert_eq!(
            provider_order_for_test(),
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
    fn symbol_graph_manifest_declares_semantic_outputs_without_reordering_providers() {
        assert_eq!(
            provider_order_for_test(),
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
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.symbol_graph")
            .expect("symbol graph manifest should exist");

        assert_eq!(
            manifest.outputs,
            &[
                "symbols",
                "definitions",
                "references",
                "scopes",
                "semantic_imports",
                "exports",
                "aliases",
                "resolution_facts",
                "generated_symbols",
                "stable_exports",
            ]
        );
        assert_eq!(
            manifest.schema_versions,
            &[SchemaVersion {
                name: "symbol-graph-facts-4",
                version: 4,
            }]
        );
    }

    #[test]
    fn module_graph_manifest_declares_base_topology_outputs_without_reordering_providers() {
        assert_eq!(
            provider_order_for_test(),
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
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.module_graph")
            .expect("module graph manifest should exist");

        assert_eq!(
            manifest.outputs,
            &[
                "resolved_imports",
                "module_nodes",
                "module_edges",
                "workspace_roots",
                "topology_packages",
                "source_sets",
                "dependency_requirements",
                "resolved_dependency_edges",
                "repo_topology_overlays",
            ]
        );
        assert!(!manifest.outputs.contains(&"import_to_package_edges"));
        assert_eq!(
            manifest.schema_versions,
            &[SchemaVersion {
                name: "module-graph-facts-2",
                version: 2,
            }]
        );
    }

    #[test]
    fn topology_outputs_are_not_sdk_prelude_exports() {
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let prelude = read_source(&crate_root.join("src/sdk/mod.rs"));

        for term in [
            ["Packages", "<'_"].concat(),
            ["Dependencies", "<'_"].concat(),
            ["SourceSets", "<'_"].concat(),
            ["RepoTopology", "<'_"].concat(),
        ] {
            assert!(
                !prelude.contains(&term),
                "unexpected topology SDK prelude export `{term}`"
            );
        }
    }

    #[test]
    fn provider_manifest_dependencies_are_deterministic_metadata() {
        let report = provider_order_report_for_test();

        assert_eq!(
            report,
            vec![
                ProviderOrderRow {
                    id: "polint.source",
                    kind: "source_discovery",
                    language_scope: "workspace",
                    inputs: vec!["workspace_config", "file_discovery"],
                    outputs: vec!["source_files"],
                },
                ProviderOrderRow {
                    id: "polint.go.syntax",
                    kind: "language_syntax",
                    language_scope: "go",
                    inputs: vec!["source_files"],
                    outputs: vec![
                        "packages",
                        "functions",
                        "imports",
                        "go_tests",
                        "branch_obligations",
                        "string_literals",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.ts.syntax",
                    kind: "language_syntax",
                    language_scope: "typescript_javascript",
                    inputs: vec!["source_files"],
                    outputs: vec![
                        "functions",
                        "imports",
                        "ts_components",
                        "ts_classes",
                        "string_literals",
                        "jsx_attributes",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.module_graph",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec!["source_files", "packages", "imports"],
                    outputs: vec![
                        "resolved_imports",
                        "module_nodes",
                        "module_edges",
                        "workspace_roots",
                        "topology_packages",
                        "source_sets",
                        "dependency_requirements",
                        "resolved_dependency_edges",
                        "repo_topology_overlays",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.symbol_graph",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "packages",
                        "imports",
                        "resolved_imports",
                        "module_nodes",
                        "module_edges",
                        "functions",
                    ],
                    outputs: vec![
                        "symbols",
                        "definitions",
                        "references",
                        "scopes",
                        "semantic_imports",
                        "exports",
                        "aliases",
                        "resolution_facts",
                        "generated_symbols",
                        "stable_exports",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.module_topology",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "imports",
                        "resolved_imports",
                        "module_nodes",
                        "module_edges",
                        "workspace_roots",
                        "topology_packages",
                        "source_sets",
                        "dependency_requirements",
                        "resolved_dependency_edges",
                        "semantic_imports",
                    ],
                    outputs: vec!["import_to_package_edges"],
                },
                ProviderOrderRow {
                    id: "polint.semantic_mir",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "symbols",
                        "references",
                        "scopes",
                        "semantic_imports",
                        "import_to_package_edges",
                    ],
                    outputs: vec![
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "unsupported_semantics",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.go.semantic",
                    kind: "whole_repo_derived",
                    language_scope: "go",
                    inputs: vec![
                        "source_files",
                        "packages",
                        "functions",
                        "go.module_roots",
                        "go.package_patterns",
                        "go.build_tags",
                        "go.include_tests",
                        "go.offline",
                    ],
                    outputs: vec![
                        "go_semantic_packages",
                        "go_semantic_functions",
                        "go_semantic_callsites",
                        "go_semantic_method_sets",
                        "go_semantic_address_taken",
                        "go_semantic_instantiated_types",
                        "go_semantic_dynamic_dispatch",
                        "go_semantic_rta_edges",
                        "go_semantic_package_errors",
                        "go_semantic_call_edges",
                        "go_semantic_interfaces",
                        "go_semantic_implements",
                        "go_semantic_instantiations",
                        "go_semantic_conversions",
                        "go_semantic_builtin_calls",
                        "go_semantic_fields",
                        "go_semantic_params",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.cfg",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "unsupported_semantics",
                    ],
                    outputs: vec![
                        "cfg_functions",
                        "cfg_nodes",
                        "basic_blocks",
                        "cfg_edges",
                        "cfg_reachability",
                        "cfg_dominators",
                        "cfg_postdominators",
                        "cfg_control_dependence",
                        "unsupported_control_flow",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.calls",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "symbols",
                        "references",
                        "semantic_imports",
                        "unsupported_semantics",
                        "resolved_imports",
                        "import_to_package_edges",
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "cfg_functions",
                        "cfg_edges",
                        "go_semantic_functions",
                        "go_semantic_callsites",
                        "go_semantic_call_edges",
                        "go_semantic_conversions",
                        "go_semantic_builtin_calls",
                    ],
                    outputs: vec!["call_sites", "call_targets", "unresolved_calls"],
                },
                ProviderOrderRow {
                    id: "polint.ts.types",
                    kind: "whole_repo_derived",
                    language_scope: "typescript_javascript",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "call_sites",
                        "ts.type_sidecar",
                        "ts.type_projects",
                        "ts.typescript_path",
                        "ts.type_timeout_ms",
                    ],
                    outputs: vec![
                        "ts_type_projects",
                        "ts_type_callables",
                        "ts_type_callsites",
                        "ts_type_callees",
                        "ts_type_receivers",
                        "ts_type_file_densities",
                        "ts_type_project_errors",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.identity",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                        "go_semantic_packages",
                    ],
                    outputs: vec!["identity_records"],
                },
                ProviderOrderRow {
                    id: "polint.abstract_domains",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "unsupported_semantics",
                        "cfg_functions",
                        "basic_blocks",
                        "cfg_edges",
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                    ],
                    outputs: vec!["domain_observations", "domain_events"],
                },
                ProviderOrderRow {
                    id: "polint.direct_summaries",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "unsupported_semantics",
                        "cfg_functions",
                        "basic_blocks",
                        "cfg_edges",
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                        "domain_observations",
                        "domain_events",
                    ],
                    outputs: vec![
                        "summary_control",
                        "summary_call",
                        "summary_memory",
                        "summary_tito",
                        "summary_events",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.entrypoints",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "symbols",
                        "references",
                        "semantic_imports",
                        "resolved_imports",
                        "import_to_package_edges",
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                    ],
                    outputs: vec![
                        "entrypoints",
                        "trust_boundaries",
                        "dispatch_edges",
                        "unresolved_framework",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.reachability",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "symbols",
                        "references",
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                        "entrypoints",
                        "identity_records",
                        "exports",
                    ],
                    outputs: vec!["reachability_roots", "call_reachability"],
                },
                ProviderOrderRow {
                    id: "polint.extensions",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "symbols",
                        "references",
                        "entrypoints",
                        "trust_boundaries",
                        "dispatch_edges",
                        "unresolved_framework",
                        "extension.providers",
                    ],
                    outputs: vec!["extension_facts", "extension_rejections"],
                },
                ProviderOrderRow {
                    id: "polint.type_value_alias",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "symbols",
                        "references",
                        "semantic_imports",
                        "resolved_imports",
                        "import_to_package_edges",
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "cfg_functions",
                        "basic_blocks",
                        "cfg_edges",
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                        "domain_observations",
                        "domain_events",
                        "summary_control",
                        "summary_call",
                        "summary_memory",
                        "summary_tito",
                        "entrypoints",
                        "trust_boundaries",
                        "dispatch_edges",
                        "unresolved_framework",
                        "extension_facts",
                        "extension_rejections",
                    ],
                    outputs: vec![
                        "type_facts",
                        "narrowed_type_facts",
                        "value_facts",
                        "allocation_tokens",
                        "access_paths",
                        "points_to_constraints",
                        "points_to_sets",
                        "alias_answers",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.semantic_graph",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "packages",
                        "imports",
                        "resolved_imports",
                        "module_nodes",
                        "scopes",
                        "call_sites",
                        "value_facts",
                        "places",
                        "go_semantic_functions",
                        "go_semantic_callsites",
                        "ts_object_allocations",
                        "ts_property_writes",
                        "ts_property_reads",
                        "ts_receiver_bindings",
                        "ts_prototype_links",
                        "adaptation_model_files",
                        "adaptation_model_budget",
                    ],
                    outputs: vec![
                        "ts_object_allocations",
                        "ts_property_writes",
                        "ts_property_reads",
                        "ts_receiver_bindings",
                        "ts_prototype_links",
                        "semantic_nodes",
                        "semantic_edges",
                        "semantic_constraints",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.solver",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "source_files",
                        "functions",
                        "call_sites",
                        "imports",
                        "resolved_imports",
                        "module_nodes",
                        "reachability_roots",
                        "semantic_constraints",
                        "semantic_nodes",
                        "go_semantic_functions",
                        "go_semantic_callsites",
                        "go_semantic_method_sets",
                        "go_semantic_address_taken",
                        "go_semantic_instantiated_types",
                        "go_semantic_dynamic_dispatch",
                        "ts_object_allocations",
                        "ts_property_writes",
                        "ts_property_reads",
                        "ts_receiver_bindings",
                        "ts_prototype_links",
                    ],
                    outputs: vec![
                        "solver_derived_edges",
                        "solver_budget_status",
                        "solver_budget_reasons",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.refined_calls",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                        "functions",
                        "symbols",
                        "entrypoints",
                        "dispatch_edges",
                        "summary_call",
                        "summary_events",
                        "type_facts",
                        "value_facts",
                        "allocation_tokens",
                        "points_to_sets",
                        "alias_answers",
                        "extension_facts",
                        "semantic_nodes",
                        "semantic_constraints",
                        "go_semantic_functions",
                        "go_semantic_callsites",
                        "ts_type_callsites",
                        "ts_type_callees",
                        "ts_type_receivers",
                        "ts_type_file_densities",
                        "solver_derived_edges",
                    ],
                    outputs: vec!["refined_call_edges"],
                },
                ProviderOrderRow {
                    id: "polint.data_flow",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "cfg_functions",
                        "cfg_nodes",
                        "cfg_edges",
                        "call_sites",
                        "call_targets",
                        "refined_call_edges",
                        "summary_tito",
                        "summary_events",
                        "type_facts",
                        "value_facts",
                        "access_paths",
                        "points_to_sets",
                        "alias_answers",
                        "entrypoints",
                        "trust_boundaries",
                        "extension_facts",
                    ],
                    outputs: vec![
                        "data_flow_nodes",
                        "data_flow_edges",
                        "data_flow_models",
                        "data_flow_budgets",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.evidence",
                    kind: "whole_repo_derived",
                    language_scope: "multi_language",
                    inputs: vec![
                        "mir_bodies",
                        "mir_operations",
                        "places",
                        "cfg_functions",
                        "cfg_nodes",
                        "cfg_edges",
                        "cfg_control_dependence",
                        "call_sites",
                        "call_targets",
                        "unresolved_calls",
                        "refined_call_edges",
                        "summary_tito",
                        "summary_events",
                        "type_facts",
                        "value_facts",
                        "access_paths",
                        "points_to_sets",
                        "alias_answers",
                        "entrypoints",
                        "trust_boundaries",
                        "dispatch_edges",
                        "extension_facts",
                        "data_flow_nodes",
                        "data_flow_edges",
                        "data_flow_models",
                        "data_flow_budgets",
                    ],
                    outputs: vec![
                        "evidence_nodes",
                        "evidence_edges",
                        "evidence_bundles",
                        "evidence_paths",
                        "evidence_slices",
                        "evidence_unknowns",
                        "evidence_omitted_regions",
                        "evidence_replay_keys",
                    ],
                },
                ProviderOrderRow {
                    id: "polint.metrics",
                    kind: "metrics_derived",
                    language_scope: "multi_language",
                    inputs: vec!["source_files", "functions"],
                    outputs: vec!["file_metrics", "function_metrics", "complexity_metrics"],
                },
            ]
        );
    }

    #[test]
    fn provider_order_report_for_test_is_path_stable() {
        let report = provider_order_report_for_test();
        let rendered = format!("{report:?}");

        assert!(!rendered.contains(env!("CARGO_MANIFEST_DIR")));
        assert!(!rendered.contains('/'));
        assert!(!rendered.contains('\\'));
        assert!(!rendered.contains("202"));
    }

    #[test]
    fn provider_manifests_are_not_public_sdk_runner_or_cli_contract() {
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib = read_source(&crate_root.join("src/lib.rs"));
        assert!(!lib.contains("pub mod analysis_kernel"));

        assert_no_manifest_contract_terms(&crate_root.join("src/runner/mod.rs"));
        assert_no_manifest_contract_terms(&crate_root.join("src/cli/mod.rs"));
        for source_path in rust_sources_under(&crate_root.join("src/sdk")) {
            assert_no_manifest_contract_terms(&source_path);
        }
    }

    fn assert_no_manifest_contract_terms(path: &Path) {
        let source = read_source(path);
        for term in ["ProviderManifest", "provider_order", "provider_manifests"] {
            assert!(
                !source.contains(term),
                "unexpected manifest contract term `{term}` in {}",
                path.display()
            );
        }
    }

    fn rust_sources_under(dir: &Path) -> Vec<PathBuf> {
        let mut sources = Vec::new();
        collect_rust_sources(dir, &mut sources);
        sources.sort();
        sources
    }

    fn collect_rust_sources(dir: &Path, sources: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read sdk source directory") {
            let entry = entry.expect("read sdk source entry");
            let path = entry.path();
            if path.is_dir() {
                collect_rust_sources(&path, sources);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                sources.push(path);
            }
        }
    }

    fn read_source(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_else(|error| {
            panic!("read {}: {error}", path.display());
        })
    }

    #[test]
    fn semantic_mir_manifest_declares_private_provider_contract() {
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.semantic_mir")
            .expect("semantic MIR manifest should exist");

        assert_eq!(manifest.primary_schema_label(), "semantic-mir-facts-1:1");
        assert_eq!(
            manifest.language_ids,
            crate::frontend::LANGUAGE_IDS_GO_AND_TS
        );
        assert_eq!(manifest.cache_policy, CachePolicy::InMemoryDerived);
        assert_eq!(manifest.precision_ceiling, PrecisionCeiling::SetupAware);
        assert!(manifest.inputs.contains(&"functions"));
        assert!(manifest.inputs.contains(&"symbols"));
        assert!(manifest.inputs.contains(&"references"));
        assert!(manifest.inputs.contains(&"scopes"));
        assert!(manifest.inputs.contains(&"semantic_imports"));
        assert!(manifest.inputs.contains(&"import_to_package_edges"));
        assert!(manifest.outputs.contains(&"mir_bodies"));
        assert!(manifest.outputs.contains(&"mir_operations"));
        assert!(manifest.outputs.contains(&"places"));
        assert!(manifest.outputs.contains(&"unsupported_semantics"));
    }

    #[test]
    fn calls_manifest_declares_private_provider_contract() {
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.calls")
            .expect("calls manifest should exist");

        assert_eq!(manifest.primary_schema_label(), "calls-facts-1:1");
        assert_eq!(
            manifest.language_ids,
            crate::frontend::LANGUAGE_IDS_GO_AND_TS
        );
        assert_eq!(manifest.cache_policy, CachePolicy::InMemoryDerived);
        assert_eq!(manifest.precision_ceiling, PrecisionCeiling::SetupAware);
        for input in [
            "source_files",
            "functions",
            "symbols",
            "references",
            "semantic_imports",
            "unsupported_semantics",
            "resolved_imports",
            "import_to_package_edges",
            "mir_bodies",
            "mir_operations",
            "places",
            "cfg_functions",
            "cfg_edges",
        ] {
            assert!(manifest.inputs.contains(&input), "missing input {input}");
        }
        assert_eq!(
            manifest.outputs,
            &["call_sites", "call_targets", "unresolved_calls"]
        );
    }

    #[test]
    fn semantic_graph_manifest_declares_ts_direct_binding_inputs() {
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.semantic_graph")
            .expect("semantic graph manifest should exist");

        for input in [
            "source_files",
            "imports",
            "resolved_imports",
            "module_nodes",
        ] {
            assert!(manifest.inputs.contains(&input), "missing input {input}");
        }
    }

    #[test]
    fn refined_calls_manifest_declares_extension_target_identity_inputs() {
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.refined_calls")
            .expect("refined calls manifest should exist");

        for input in ["functions", "symbols", "extension_facts"] {
            assert!(manifest.inputs.contains(&input), "missing input {input}");
        }
        assert!(manifest.outputs.contains(&"refined_call_edges"));
    }

    #[test]
    fn demand_query_internals_are_not_public_sdk_runner_cli_or_docs_surface() {
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));

        // Specific internal type and module names that must not appear in
        // public surfaces.
        let demand_markers = [
            "QueryContext",
            "QueryKind",
            "QueryBudget",
            "QueryTrace",
            "QuarantineSet",
            "QuarantineEntry",
            "QuarantineReason",
            "SccComponent",
            "SccGraph",
            "SccCacheEntry",
            "SccFixpointStatus",
            "DependencyRead",
            "DependencyReadKind",
            "MemoEntry",
            "demand_query_key",
            "analysis::demand",
            "DemandQuery",
            "demand::query",
            "demand::context",
            "demand::scc",
            "demand::quarantine",
        ];

        // Check SDK sources
        for source_path in rust_sources_under(&crate_root.join("src/sdk")) {
            let source = read_source(&source_path);
            for marker in &demand_markers {
                assert!(
                    !source.contains(marker),
                    "demand query internal `{marker}` leaked into SDK: {}",
                    source_path.display()
                );
            }
        }

        // Check runner
        let runner = read_source(&crate_root.join("src/runner/mod.rs"));
        for marker in &demand_markers {
            assert!(
                !runner.contains(marker),
                "demand query internal `{marker}` leaked into runner"
            );
        }

        // Check CLI
        let cli = read_source(&crate_root.join("src/cli/mod.rs"));
        for marker in &demand_markers {
            assert!(
                !cli.contains(marker),
                "demand query internal `{marker}` leaked into CLI"
            );
        }

        // Check lib.rs
        let lib = read_source(&crate_root.join("src/lib.rs"));
        assert!(
            !lib.contains("pub mod demand"),
            "demand module should not be public in lib.rs"
        );

        // Check README
        let readme_path = crate_root
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("README.md");
        if readme_path.exists() {
            let readme = read_source(&readme_path);
            for marker in &demand_markers {
                assert!(
                    !readme.contains(marker),
                    "demand query internal `{marker}` leaked into README"
                );
            }
        }

        // Check docs/facts
        let docs_facts = crate_root
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("docs/facts");
        if docs_facts.exists() {
            for source_path in rust_sources_under(&docs_facts) {
                let source = read_source(&source_path);
                for marker in &demand_markers {
                    assert!(
                        !source.contains(marker),
                        "demand query internal `{marker}` leaked into docs/facts: {}",
                        source_path.display()
                    );
                }
            }
        }
    }

    #[test]
    fn direct_summaries_provider_manifest_declares_private_outputs() {
        let manifest = provider_manifests()
            .iter()
            .find(|manifest| manifest.id == "polint.direct_summaries")
            .expect("direct summaries manifest should exist");

        assert_eq!(manifest.primary_schema_label(), "direct-summary-facts-1:1");
        assert_eq!(
            manifest.language_ids,
            crate::frontend::LANGUAGE_IDS_GO_AND_TS
        );
        assert_eq!(manifest.cache_policy, CachePolicy::InMemoryDerived);
        assert_eq!(manifest.precision_ceiling, PrecisionCeiling::SetupAware);
        for input in [
            "source_files",
            "functions",
            "mir_bodies",
            "mir_operations",
            "places",
            "unsupported_semantics",
            "cfg_functions",
            "basic_blocks",
            "cfg_edges",
            "call_sites",
            "call_targets",
            "unresolved_calls",
            "domain_observations",
            "domain_events",
        ] {
            assert!(manifest.inputs.contains(&input), "missing input {input}");
        }
        assert_eq!(
            manifest.outputs,
            &[
                "summary_control",
                "summary_call",
                "summary_memory",
                "summary_tito",
                "summary_events",
            ]
        );
    }

    #[test]
    fn syntax_restore_mask_satisfies_every_enabled_provider_manifest_input() {
        use crate::analysis_api::FactFamily;
        use crate::analysis_plan::{
            SyntaxRestoreMask, is_shallow_provider, is_syntax_provider,
            syntax_restore_mask_for_demand,
        };

        // Exhaustive classification over every FactFamily so any newly added
        // syntax family fails to compile here until mapped in SyntaxRestoreMask.
        let mut family_syntax_bits = SyntaxRestoreMask::EMPTY;
        for &family in FactFamily::ALL {
            let bit = match family {
                FactFamily::Package => Some(SyntaxRestoreMask::PACKAGES),
                FactFamily::Function => Some(SyntaxRestoreMask::FUNCTIONS),
                FactFamily::Import => Some(SyntaxRestoreMask::IMPORTS),
                FactFamily::BranchObligation => Some(SyntaxRestoreMask::BRANCHES),
                FactFamily::Test => Some(SyntaxRestoreMask::TESTS),
                FactFamily::Coverage => Some(SyntaxRestoreMask::COVERAGE),
                FactFamily::TsComponent => Some(SyntaxRestoreMask::TS_COMPONENTS),
                FactFamily::TsClass => Some(SyntaxRestoreMask::TS_CLASSES),
                FactFamily::StringLiteral => Some(SyntaxRestoreMask::STRING_LITERALS),
                FactFamily::JsxAttribute => Some(SyntaxRestoreMask::JSX_ATTRIBUTES),
                FactFamily::SourceFile
                | FactFamily::ResolvedImport
                | FactFamily::ModuleNode
                | FactFamily::ModuleEdge
                | FactFamily::WorkspaceRoot
                | FactFamily::TopologyPackage
                | FactFamily::SourceSet
                | FactFamily::DependencyRequirement
                | FactFamily::ResolvedDependencyEdge
                | FactFamily::ImportToPackage
                | FactFamily::RepoTopologyOverlay
                | FactFamily::Scope
                | FactFamily::SemanticImport
                | FactFamily::Export
                | FactFamily::Alias
                | FactFamily::Resolution
                | FactFamily::GeneratedSymbol
                | FactFamily::StableExport
                | FactFamily::Symbol
                | FactFamily::Definition
                | FactFamily::Reference
                | FactFamily::FileMetric
                | FactFamily::FunctionMetric
                | FactFamily::ComplexityMetric
                | FactFamily::Place
                | FactFamily::MirBody
                | FactFamily::MirOperation
                | FactFamily::CfgFunction
                | FactFamily::CfgNode
                | FactFamily::BasicBlock
                | FactFamily::CfgEdge
                | FactFamily::CfgReachability
                | FactFamily::CfgDominator
                | FactFamily::CfgPostDominator
                | FactFamily::CfgControlDependence
                | FactFamily::UnsupportedControlFlow
                | FactFamily::CallSite
                | FactFamily::CallTarget
                | FactFamily::UnresolvedCall
                | FactFamily::RefinedCallEdge
                | FactFamily::DataFlowNode
                | FactFamily::DataFlowEdge
                | FactFamily::DataFlowModel
                | FactFamily::DataFlowBudget
                | FactFamily::EvidenceNode
                | FactFamily::EvidenceEdge
                | FactFamily::EvidenceBundle
                | FactFamily::EvidencePath
                | FactFamily::EvidenceSlice
                | FactFamily::EvidenceUnknown
                | FactFamily::EvidenceOmittedRegion
                | FactFamily::EvidenceReplayKey
                | FactFamily::DomainObservation
                | FactFamily::DomainEvent
                | FactFamily::SummaryControl
                | FactFamily::SummaryCall
                | FactFamily::SummaryMemory
                | FactFamily::SummaryTito
                | FactFamily::SummaryEvent
                | FactFamily::ExtensionFact
                | FactFamily::Entrypoint
                | FactFamily::TrustBoundary
                | FactFamily::DispatchEdge
                | FactFamily::UnresolvedFramework
                | FactFamily::Type
                | FactFamily::NarrowedType
                | FactFamily::Value
                | FactFamily::AllocationToken
                | FactFamily::AccessPath
                | FactFamily::PointsToConstraint
                | FactFamily::PointsToSet
                | FactFamily::AliasAnswer
                | FactFamily::AdaptationModel
                | FactFamily::SolverDerivedEdge
                | FactFamily::TypeValueAliasEvent
                | FactFamily::MirStatement
                | FactFamily::MirTerminator
                | FactFamily::UnsupportedSemantic
                | FactFamily::GoSemantic
                | FactFamily::TsObjectModel
                | FactFamily::TsTypes
                | FactFamily::Identity
                | FactFamily::Reachability
                | FactFamily::SemanticGraph => None,
            };
            if let Some(bit) = bit {
                family_syntax_bits = family_syntax_bits.union(bit);
            }
        }
        assert_eq!(
            family_syntax_bits.union(SyntaxRestoreMask::GO_TYPES),
            SyntaxRestoreMask::ALL,
            "exhaustive FactFamily syntax bits plus GO_TYPES must equal SyntaxRestoreMask::ALL"
        );

        let manifests_by_id: BTreeMap<&str, &ProviderManifest> = provider_manifests()
            .iter()
            .map(|manifest| (manifest.id, manifest))
            .collect();

        // Every declared output of a syntax provider must map to a syntax restore bit.
        let mut syntax_outputs = BTreeSet::new();
        for manifest in provider_manifests() {
            if is_syntax_provider(manifest.id) {
                for &output in manifest.outputs {
                    assert!(
                        syntax_restore_mask_for_manifest_input(output).is_some(),
                        "syntax provider {} declares unmapped output {output}",
                        manifest.id
                    );
                    syntax_outputs.insert(output);
                }
            }
        }

        for &demand in &FactDemand::ALL {
            let demands = BTreeSet::from([demand]);
            let enabled = providers_enabled_by_demand(&demands);
            let mask = syntax_restore_mask_for_demand(&demands, &enabled);

            for &provider_id in &enabled {
                let manifest = manifests_by_id[provider_id];
                if !is_shallow_provider(provider_id) {
                    assert_eq!(
                        mask,
                        SyntaxRestoreMask::ALL,
                        "demand {} enables non-shallow provider {provider_id} without full restore mask",
                        demand.label()
                    );
                    continue;
                }
                for &input in manifest.inputs {
                    match input {
                        "workspace_config" | "file_discovery" | "source_files" => {}
                        syntax_input => {
                            let required = syntax_restore_mask_for_manifest_input(syntax_input)
                                .unwrap_or_else(|| {
                                    panic!(
                                        "shallow provider {provider_id} declares unrecognized input {syntax_input}"
                                    )
                                });
                            assert!(
                                mask.contains(required),
                                "demand {} enables {provider_id} requiring syntax input {syntax_input}",
                                demand.label()
                            );
                        }
                    }
                }
            }
        }
        assert!(!syntax_outputs.is_empty());
    }
}
