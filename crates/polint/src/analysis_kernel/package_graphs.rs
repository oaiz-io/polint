//! Orchestration for opted-in TS/JS stored package graphs in [`super::AnalysisKernel`].
//!
//! Runs after outer source loading and before the outer provider host session
//! is installed, so isolated per-package builds never nest inside a borrowed
//! thread-local host session and reuse the outer DB's already-loaded `Arc<str>`
//! source buffers without duplicate disk reads.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;
use sha2::{Digest as _, Sha256};

use super::AnalysisKernel;
use crate::analysis_api::SourceFile;
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::package_graph::{
    CanonicalHasher, EntryConfig, GraphKey, LocalRequestFingerprint, PackageIdentity,
    compute_package_local_fingerprint, install_of,
};
use crate::analysis_neutral::points_to::facts::PointsToBudgetStatus;
use crate::analysis_neutral::solver::budget::SolverBudget;
use crate::cache::Cache;
use crate::cache::package_graphs::{LocalPackageGraphStore, PackageGraphStore};
use crate::config::LoadedConfig;
use crate::core::AnalysisDb;
use crate::ts::module_graph::TsResolverConfig;
use crate::ts::module_graph::selection::{SelectedPackage, SelectedRequestTarget, SelectionOutput};
use crate::ts::points_to::package_graph::codec::{
    decode_and_verify_ts_package_graph, encode_ts_package_graph, validate_ts_package_graph,
};
use crate::ts::points_to::package_graph::{
    StitchError, Tree, TsPackageGraph, export_with_identity, project_stitched_graphs,
};
use crate::ts::semantic_graph_build::PreparedTsPackageGraphProjection;

/// Summary counters for one `prepare_ts_package_graph_projection` run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PackageGraphRunStats {
    pub(crate) hits: usize,
    pub(crate) misses: usize,
    pub(crate) builds: usize,
    pub(crate) exports: usize,
    pub(crate) repairs: usize,
    pub(crate) store_puts: usize,
    pub(crate) store_put_failures: usize,
    pub(crate) fallbacks: usize,
    pub(crate) distinct_keys: usize,
    pub(crate) reused_duplicate_keys: usize,
    pub(crate) bytes_read: u64,
    pub(crate) bytes_written: u64,
}

#[cfg(test)]
thread_local! {
    static TEST_STORE_OVERRIDE: std::cell::RefCell<Option<Arc<dyn PackageGraphStore>>> =
        const { std::cell::RefCell::new(None) };
    static LAST_RUN_STATS: std::cell::RefCell<PackageGraphRunStats> =
        std::cell::RefCell::new(PackageGraphRunStats::default());
}

#[cfg(test)]
pub(crate) fn with_test_package_graph_store<R>(
    store: Arc<dyn PackageGraphStore>,
    f: impl FnOnce() -> R,
) -> R {
    let previous = TEST_STORE_OVERRIDE.with(|slot| slot.borrow_mut().replace(store));
    struct Guard(Option<Arc<dyn PackageGraphStore>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_STORE_OVERRIDE.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let _guard = Guard(previous);
    f()
}

#[cfg(test)]
pub(crate) fn take_package_graph_run_stats_for_test() -> PackageGraphRunStats {
    LAST_RUN_STATS.with(|stats| std::mem::take(&mut *stats.borrow_mut()))
}

#[cfg(test)]
pub(crate) fn take_extension_discovery_roots_for_test() -> Vec<PathBuf> {
    crate::analysis::extensions::discovery::take_extension_discovery_roots_for_test()
}

#[cfg(test)]
pub(crate) fn take_adaptation_model_discovery_roots_for_test() -> Vec<PathBuf> {
    crate::analysis::semantic_graph::provider::take_adaptation_model_discovery_roots_for_test()
}

#[cfg(test)]
pub(crate) fn take_prepared_ts_bridge_fallbacks_for_test() -> usize {
    crate::analysis::semantic_graph::provider::take_prepared_ts_bridge_fallbacks_for_test()
}

#[cfg(test)]
fn record_run_stats(stats: &PackageGraphRunStats) {
    LAST_RUN_STATS.with(|slot| {
        let mut guard = slot.borrow_mut();
        guard.hits += stats.hits;
        guard.misses += stats.misses;
        guard.builds += stats.builds;
        guard.exports += stats.exports;
        guard.repairs += stats.repairs;
        guard.store_puts += stats.store_puts;
        guard.store_put_failures += stats.store_put_failures;
        guard.fallbacks += stats.fallbacks;
        guard.distinct_keys += stats.distinct_keys;
        guard.reused_duplicate_keys += stats.reused_duplicate_keys;
        guard.bytes_read += stats.bytes_read;
        guard.bytes_written += stats.bytes_written;
    });
}

struct PackageBuildPlan<'a> {
    pkg: &'a SelectedPackage,
    identity: PackageIdentity,
    key: GraphKey,
    local_fp: String,
    source_hashes: Vec<(String, String)>,
    data_hashes: Vec<(String, String)>,
    local_requests: Vec<LocalRequestFingerprint>,
}

/// Canonical policy identifier for [`TsResolverConfig`], preserving exact
/// condition, main-field, and alias-field ordering.
pub(crate) fn resolver_policy_label(config: &TsResolverConfig) -> String {
    match config {
        TsResolverConfig::Conservative => "conservative".to_string(),
        TsResolverConfig::WithPackages(config) => {
            format!("one build of a package, {}", resolver_policy_label(config))
        }
        TsResolverConfig::Configured(profile) => {
            let mut hasher = CanonicalHasher::new("polint-ts-resolver-policy-v1");
            hasher.update_str_slice(&profile.shared_conditions);
            hasher.update_str_slice(&profile.main_fields);
            hasher.update_u64(profile.alias_fields.len() as u64);
            for group in &profile.alias_fields {
                hasher.update_str_slice(group);
            }
            format!("configured:{}", hasher.finalize_hex())
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn qualify_path(package: &str, inner: &str) -> String {
    if package == "." {
        inner.to_string()
    } else {
        format!("{package}/{inner}")
    }
}

fn extended_ts_config_paths(
    pkg_root: &Path,
    source_files: &[(&str, &str)],
    data_files: &[(&str, &str)],
) -> Vec<String> {
    let mut dirs = BTreeSet::new();
    dirs.insert(String::new());
    for (path, _) in source_files.iter().chain(data_files.iter()) {
        let mut parent = Path::new(path).parent();
        while let Some(dir) = parent {
            let norm = dir.to_string_lossy().replace('\\', "/");
            let norm = norm.trim_start_matches("./").trim_end_matches('/');
            if norm.is_empty() {
                break;
            }
            dirs.insert(norm.to_string());
            parent = dir.parent();
        }
    }
    let mut seeds = Vec::new();
    for dir in &dirs {
        for file_name in ["tsconfig.json", "jsconfig.json"] {
            let rel = if dir.is_empty() {
                file_name.to_string()
            } else {
                format!("{dir}/{file_name}")
            };
            seeds.push(rel);
        }
    }
    crate::ts::tsconfig_chain::extended_ts_config_candidates(
        pkg_root,
        seeds.iter().map(String::as_str),
    )
}

fn resolve_store(cache: &Cache, workspace_root: &Path) -> Option<Arc<dyn PackageGraphStore>> {
    if !cache.is_enabled() {
        return None;
    }
    #[cfg(test)]
    if let Some(store) = TEST_STORE_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return Some(store);
    }
    LocalPackageGraphStore::resolve_for_cache(cache, workspace_root)
        .map(|store| Arc::new(store) as Arc<dyn PackageGraphStore>)
}

fn project_local_requests_for_package(
    selection: &SelectionOutput,
    pkg_name: &str,
) -> Vec<LocalRequestFingerprint> {
    let mut out = Vec::new();
    for ((whole_importer, specifier, syntax), target) in &selection.resolved_requests {
        let (importer_pkg, importer_inner) = install_of(whole_importer);
        if importer_pkg != pkg_name || importer_inner.is_empty() {
            continue;
        }
        let (local_targets, open_or_alternatives, external_boundary) = match target {
            SelectedRequestTarget::File(target_rel) => {
                let (target_pkg, target_inner) = install_of(target_rel);
                if target_pkg == pkg_name && !target_inner.is_empty() {
                    (vec![target_inner.to_string()], false, false)
                } else {
                    (Vec::new(), false, true)
                }
            }
            SelectedRequestTarget::Alternatives(targets) => {
                let mut locals = BTreeSet::new();
                let mut external = false;
                for target_rel in targets {
                    let (target_pkg, target_inner) = install_of(target_rel);
                    if target_pkg == pkg_name && !target_inner.is_empty() {
                        locals.insert(target_inner.to_string());
                    } else {
                        external = true;
                    }
                }
                (locals.into_iter().collect(), true, external)
            }
            SelectedRequestTarget::Open(_) => (Vec::new(), true, false),
        };
        out.push(LocalRequestFingerprint {
            file: importer_inner.to_string(),
            specifier: specifier.clone(),
            syntax: *syntax,
            local_targets,
            open_or_alternatives,
            external_boundary,
        });
    }
    out.sort();
    out
}

fn compute_tree_link_digest(tree: &Tree) -> String {
    let mut hasher = CanonicalHasher::new("polint-package-graph-links-v1");
    hasher.update_u64(tree.links.len() as u64);
    for ((pkg, file, specifier, syntax), link) in &tree.links {
        hasher.update_str(pkg);
        hasher.update_str(file);
        hasher.update_str(specifier);
        hasher.update_tag(match syntax {
            crate::analysis_api::ImportSyntax::Import => 1,
            crate::analysis_api::ImportSyntax::Require => 2,
            crate::analysis_api::ImportSyntax::DynamicImport => 3,
        });
        hasher.update_tag(u8::from(link.alternatives));
        hasher.update_u64(link.files.len() as u64);
        for (target_pkg, target_file) in &link.files {
            hasher.update_str(target_pkg);
            hasher.update_str(target_file);
        }
    }
    hasher.finalize_hex()
}

#[derive(Debug, thiserror::Error)]
#[error("isolated package `{package}` exceeded solver budget: {events}")]
struct OverBudget {
    package: String,
    events: String,
}

fn build_and_validate_single_package(
    plan: &PackageBuildPlan<'_>,
    db_ts_files: &BTreeMap<&str, &SourceFile>,
    resolver_config: &TsResolverConfig,
    solver_budget: &SolverBudget,
    inner_parallel: bool,
) -> anyhow::Result<TsPackageGraph> {
    let mut shared_sources: Vec<(
        PathBuf,
        String,
        crate::internal_core::Language,
        Arc<str>,
        String,
    )> = Vec::with_capacity(plan.pkg.source_files.len());
    let mut expected_sources: BTreeMap<String, &str> = BTreeMap::new();
    for inner in &plan.pkg.source_files {
        let whole_path = qualify_path(&plan.pkg.name, inner);
        let sf = db_ts_files.get(whole_path.as_str()).ok_or_else(|| {
            anyhow::anyhow!(
                "selected TS/JS file `{whole_path}` for package `{}` missing from outer DB",
                plan.pkg.name
            )
        })?;
        shared_sources.push((
            plan.pkg.root.join(inner),
            inner.clone(),
            sf.language,
            Arc::clone(&sf.source),
            sf.content_hash.clone(),
        ));
        expected_sources.insert(inner.clone(), sf.source.as_ref());
    }

    let pkg_loaded = LoadedConfig::for_isolated_package_unit(&plan.pkg.root);
    let pkg_out = AnalysisKernel::run_for_isolated_ts_package_build_with_sources(
        &pkg_loaded,
        &shared_sources,
        resolver_config.clone(),
        inner_parallel,
    )?;
    #[cfg(test)]
    let small = SMALL_BUDGET.with_borrow(|small| small.contains(&plan.pkg.name));
    #[cfg(test)]
    let small_budget = SolverBudget {
        points_to: crate::analysis_neutral::solver::budget::PointsToSubBudget {
            max_steps: 1,
            ..solver_budget.points_to
        },
        ..*solver_budget
    };
    #[cfg(test)]
    let solver_budget = if small { &small_budget } else { solver_budget };
    let graph = export_with_identity(
        &pkg_out.db,
        pkg_out.ts_capture,
        plan.identity.clone(),
        solver_budget,
    )?;
    // Drop the isolated DB immediately so peak memory stays bounded across packages.
    drop(pkg_out.db);

    if graph.budget.status != PointsToBudgetStatus::WithinBudget || !graph.budget.events.is_empty()
    {
        return Err(OverBudget {
            package: plan.pkg.name.clone(),
            events: format!("{:?}", graph.budget.events),
        }
        .into());
    }
    validate_ts_package_graph(
        &graph,
        Some(&plan.pkg.source_files),
        Some(&expected_sources),
    )
    .map_err(|err| anyhow::anyhow!("fresh package `{}` failed validation: {err}", plan.pkg.name))?;

    // Re-check mutable package manifests/configs before accepting or publishing.
    let source_refs: Vec<(&str, &str)> = plan
        .source_hashes
        .iter()
        .map(|(p, h)| (p.as_str(), h.as_str()))
        .collect();
    let data_refs: Vec<(&str, &str)> = plan
        .data_hashes
        .iter()
        .map(|(p, h)| (p.as_str(), h.as_str()))
        .collect();
    let extra_configs = extended_ts_config_paths(&plan.pkg.root, &source_refs, &data_refs);
    let rechecked_fp = compute_package_local_fingerprint(
        &plan.pkg.root,
        &plan.identity.entry.resolver_policy,
        &source_refs,
        &data_refs,
        &plan.local_requests,
        &extra_configs,
    )?;
    if rechecked_fp != plan.local_fp {
        anyhow::bail!(
            "package `{}` manifests/configs changed during isolated build; refusing stale publication",
            plan.pkg.name
        );
    }

    Ok(graph)
}

fn publish_to_store(
    store: &dyn PackageGraphStore,
    key: &GraphKey,
    graph: &TsPackageGraph,
    pkg_name: &str,
    stats: &mut PackageGraphRunStats,
) {
    match encode_ts_package_graph(graph, key) {
        Ok(encoded) => {
            let len = encoded.len() as u64;
            match store.put(key, &encoded) {
                Ok(()) => {
                    stats.store_puts += 1;
                    stats.bytes_written += len;
                }
                Err(error) => {
                    stats.store_put_failures += 1;
                    tracing::debug!(
                        target: "polint::kernel::package_graphs",
                        package = pkg_name,
                        key = %key,
                        error = %error,
                        "failed to publish package graph to store; continuing with in-memory graph"
                    );
                }
            }
        }
        Err(error) => {
            stats.store_put_failures += 1;
            tracing::debug!(
                target: "polint::kernel::package_graphs",
                package = pkg_name,
                key = %key,
                error = %error,
                "package graph not persisted (codec/size limit); continuing with in-memory graph"
            );
        }
    }
}

#[cfg(test)]
thread_local! {
    static WHOLE_PROGRAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SMALL_BUDGET: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `check` with a budget the graphs of these installed packages go over.
#[cfg(test)]
pub(crate) fn with_small_budget_for_test<T>(installs: &[&str], check: impl FnOnce() -> T) -> T {
    let names = installs.iter().map(ToString::to_string).collect();
    SMALL_BUDGET.set(names);
    let result = check();
    SMALL_BUDGET.take();
    result
}

/// Runs `check` without joined graphs: every file is analysed as one program.
#[cfg(test)]
pub(crate) fn with_whole_program_for_test<T>(check: impl FnOnce() -> T) -> T {
    WHOLE_PROGRAM.set(true);
    let result = check();
    WHOLE_PROGRAM.set(false);
    result
}

/// Loads cached TS/JS package graphs or builds misses in isolation, then runs
/// the shared pre-solve stitch projection ready for `polint.semantic_graph`.
///
/// The packages whose own graph could not be built are put into `unbuilt`, with the reason.
///
/// Returns `None` on any unrecoverable mismatch, budget failure, or unpinnable
/// input so the outer run falls back cleanly to ordinary whole-program analysis
/// over the exact loaded files without mutating DB facts.
pub(crate) fn prepare_ts_package_graph_projection(
    loaded: &LoadedConfig,
    db: &AnalysisDb,
    selection: &SelectionOutput,
    cache: &Cache,
    solver_budget: &SolverBudget,
    parallel: bool,
    unbuilt: &mut BTreeMap<String, String>,
) -> Option<PreparedTsPackageGraphProjection> {
    #[cfg(test)]
    if WHOLE_PROGRAM.get() {
        return None;
    }
    let total_started = std::time::Instant::now();
    let mut stats = PackageGraphRunStats::default();

    let finish_fallback = |reason: &str,
                           stats: &mut PackageGraphRunStats|
     -> Option<PreparedTsPackageGraphProjection> {
        stats.fallbacks += 1;
        tracing::debug!(
            target: "polint::kernel::package_graphs",
            reason,
            "falling back to whole-program TS analysis"
        );
        #[cfg(test)]
        record_run_stats(stats);
        None
    };

    // 1. Verify outer DB TS/JS files match selection exactly (set & SHA-256).
    let db_ts_files: BTreeMap<&str, &SourceFile> = db
        .files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .map(|file| (file.relative_path.as_str(), file))
        .collect();
    if db_ts_files.len() != selection.whole_source_files.len() {
        return finish_fallback(
            "loaded TS/JS file count disagrees with entry selection",
            &mut stats,
        );
    }
    for rel in &selection.whole_source_files {
        let Some(sf) = db_ts_files.get(rel.as_str()) else {
            return finish_fallback("selected TS/JS file missing from loaded DB", &mut stats);
        };
        let Some(expected_sha) = selection.source_sha256.get(rel.as_str()) else {
            return finish_fallback("selected TS/JS file missing SHA-256 digest", &mut stats);
        };
        let actual_sha = sha256_hex(sf.source.as_bytes());
        if actual_sha != *expected_sha {
            return finish_fallback(
                "loaded TS/JS source changed after entry selection",
                &mut stats,
            );
        }
    }

    let non_empty_packages: Vec<&SelectedPackage> = selection
        .packages
        .iter()
        .filter(|pkg| !pkg.source_files.is_empty())
        .collect();
    if non_empty_packages.is_empty() {
        return finish_fallback("selection has no non-empty TS/JS packages", &mut stats);
    }

    // 2. Compute canonical identities & GraphKeys BEFORE any store lookup.
    let resolver_policy = resolver_policy_label(&selection.resolver_config);
    let conditions = selection.resolver_config.entry_conditions();
    let models_digest = crate::analysis_neutral::adaptation::platform::digest_evidence();

    let mut plans = Vec::with_capacity(non_empty_packages.len());
    for pkg in non_empty_packages {
        let mut source_hashes = Vec::with_capacity(pkg.source_files.len());
        for inner in &pkg.source_files {
            let whole = qualify_path(&pkg.name, inner);
            let Some(sha) = selection.source_sha256.get(&whole) else {
                return finish_fallback("missing selected source SHA-256", &mut stats);
            };
            source_hashes.push((inner.clone(), sha.clone()));
        }
        let mut data_hashes = Vec::with_capacity(pkg.data_files.len());
        for inner in &pkg.data_files {
            let whole = qualify_path(&pkg.name, inner);
            let Some(sha) = selection.data_sha256.get(&whole) else {
                return finish_fallback("missing selected data SHA-256", &mut stats);
            };
            data_hashes.push((inner.clone(), sha.clone()));
        }
        let local_requests = project_local_requests_for_package(selection, &pkg.name);
        let source_refs: Vec<(&str, &str)> = source_hashes
            .iter()
            .map(|(p, h)| (p.as_str(), h.as_str()))
            .collect();
        let data_refs: Vec<(&str, &str)> = data_hashes
            .iter()
            .map(|(p, h)| (p.as_str(), h.as_str()))
            .collect();
        let extra_configs = extended_ts_config_paths(&pkg.root, &source_refs, &data_refs);
        let local_fp = match compute_package_local_fingerprint(
            &pkg.root,
            &resolver_policy,
            &source_refs,
            &data_refs,
            &local_requests,
            &extra_configs,
        ) {
            Ok(fp) => fp,
            Err(error) => {
                tracing::debug!(
                    target: "polint::kernel::package_graphs",
                    package = %pkg.name,
                    error = %error,
                    "cannot pin package manifests/configs; falling back to whole-program analysis"
                );
                return finish_fallback("unpinnable package manifest/config", &mut stats);
            }
        };
        let entry = EntryConfig::read_with_policy(
            &pkg.root,
            &conditions,
            &resolver_policy,
            local_fp.clone(),
        );
        let ts_binding_params =
            crate::ts::binding::store::ts_direct_binding_provider_parameter_digest();
        let identity = PackageIdentity::read_with_entry_and_budget(
            &pkg.root,
            source_refs.iter().copied(),
            None,
            entry,
            solver_budget,
            &ts_binding_params.value,
            &models_digest,
        );
        let key = identity.key();
        plans.push(PackageBuildPlan {
            pkg,
            identity,
            key,
            local_fp,
            source_hashes,
            data_hashes,
            local_requests,
        });
    }

    // 3. Deduplicate distinct GraphKeys so duplicate identical installs load/build once.
    let mut representative_by_key: BTreeMap<GraphKey, usize> = BTreeMap::new();
    for (idx, plan) in plans.iter().enumerate() {
        match representative_by_key.entry(plan.key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(idx);
            }
            std::collections::btree_map::Entry::Occupied(_) => {
                stats.reused_duplicate_keys += 1;
            }
        }
    }
    stats.distinct_keys = representative_by_key.len();

    let store = resolve_store(cache, &loaded.root);

    // 4. Probe store for each distinct key; collect misses to build.
    let mut resolved_by_key: BTreeMap<GraphKey, (Arc<TsPackageGraph>, bool)> = BTreeMap::new();
    let mut misses: Vec<(GraphKey, usize, bool)> = Vec::new();
    for (&key, &rep_idx) in &representative_by_key {
        let plan = &plans[rep_idx];
        let mut expected_sources: BTreeMap<String, &str> = BTreeMap::new();
        for inner in &plan.pkg.source_files {
            let whole = qualify_path(&plan.pkg.name, inner);
            let Some(sf) = db_ts_files.get(whole.as_str()) else {
                return finish_fallback("missing source for validation", &mut stats);
            };
            expected_sources.insert(inner.clone(), sf.source.as_ref());
        }

        let Some(store_ref) = store.as_deref() else {
            stats.misses += 1;
            misses.push((key, rep_idx, false));
            continue;
        };
        match store_ref.get(&key) {
            Ok(Some(bytes)) => {
                stats.bytes_read += bytes.len() as u64;
                match decode_and_verify_ts_package_graph(
                    &bytes,
                    &key,
                    Some(&plan.identity),
                    Some(&plan.pkg.source_files),
                    Some(&expected_sources),
                ) {
                    Ok(graph) => {
                        stats.hits += 1;
                        resolved_by_key.insert(key, (Arc::new(graph), true));
                    }
                    Err(error) => {
                        tracing::debug!(
                            target: "polint::kernel::package_graphs",
                            package = %plan.pkg.name,
                            key = %key,
                            error = %error,
                            "stored package graph failed verification; rebuilding and repairing"
                        );
                        stats.misses += 1;
                        stats.repairs += 1;
                        misses.push((key, rep_idx, true));
                    }
                }
            }
            Ok(None) => {
                stats.misses += 1;
                misses.push((key, rep_idx, false));
            }
            Err(error) => {
                tracing::debug!(
                    target: "polint::kernel::package_graphs",
                    package = %plan.pkg.name,
                    key = %key,
                    error = %error,
                    "package graph store read failed; rebuilding in memory"
                );
                stats.misses += 1;
                misses.push((key, rep_idx, false));
            }
        }
    }

    // 5. Build misses in isolation, reusing outer Arc<str> buffers.
    if !misses.is_empty() {
        let build_one = |&(key, rep_idx, _is_repair): &(GraphKey, usize, bool),
                         inner_parallel: bool|
         -> anyhow::Result<(GraphKey, usize, TsPackageGraph)> {
            let plan = &plans[rep_idx];
            let graph = build_and_validate_single_package(
                plan,
                &db_ts_files,
                &selection.resolver_config,
                solver_budget,
                inner_parallel,
            )?;
            Ok((key, rep_idx, graph))
        };

        type Built = (GraphKey, usize, TsPackageGraph);
        let failed = |error: anyhow::Error, plan: &PackageBuildPlan<'_>| {
            let over = error.is::<OverBudget>();
            let why = if over {
                "over the budget"
            } else {
                "its analysis failed"
            };
            (plan.pkg.name.clone(), why.to_string(), error)
        };
        let built_results: Vec<Result<Built, (String, String, anyhow::Error)>> = if parallel
            && misses.len() > 1
        {
            misses
                .par_iter()
                .map(|item| build_one(item, false).map_err(|error| failed(error, &plans[item.1])))
                .collect()
        } else {
            misses
                .iter()
                .map(|item| {
                    build_one(item, parallel).map_err(|error| failed(error, &plans[item.1]))
                })
                .collect()
        };

        for result in built_results {
            match result {
                Ok((key, rep_idx, graph)) => {
                    stats.builds += 1;
                    stats.exports += 1;
                    if let Some(store_ref) = store.as_deref() {
                        publish_to_store(
                            store_ref,
                            &key,
                            &graph,
                            &plans[rep_idx].pkg.name,
                            &mut stats,
                        );
                    }
                    resolved_by_key.insert(key, (Arc::new(graph), false));
                }
                Err((package, why, error)) => {
                    tracing::debug!(
                        target: "polint::kernel::package_graphs",
                        package = %package,
                        error = %error,
                        "isolated package build failed"
                    );
                    unbuilt.insert(package, why);
                }
            }
        }
        if !unbuilt.is_empty() {
            return finish_fallback("isolated package build failed", &mut stats);
        }
    }

    // 6. Stitch projection with single-shot repair retry if a cached hit has an
    //    invalid cross-package boundary.
    let mut retried_packages: BTreeSet<String> = BTreeSet::new();
    let (named_graphs, graph_keys, link_digest, projection) = loop {
        let mut named_graphs: Vec<(String, Arc<TsPackageGraph>)> = Vec::with_capacity(plans.len());
        let mut graph_keys: Vec<(String, GraphKey)> = Vec::with_capacity(plans.len());
        for plan in &plans {
            let (graph_arc, _) = resolved_by_key.get(&plan.key)?;
            named_graphs.push((plan.pkg.name.clone(), Arc::clone(graph_arc)));
            graph_keys.push((plan.pkg.name.clone(), plan.key));
        }
        named_graphs.sort_by(|a, b| a.0.cmp(&b.0));
        graph_keys.sort_by(|a, b| a.0.cmp(&b.0));

        let pkg_roots: BTreeMap<&str, &Path> = plans
            .iter()
            .map(|plan| (plan.pkg.name.as_str(), plan.pkg.root.as_path()))
            .collect();
        let tree_inputs: Vec<(&str, &Path, &TsPackageGraph)> = named_graphs
            .iter()
            .map(|(name, graph)| (name.as_str(), pkg_roots[name.as_str()], graph.as_ref()))
            .collect();
        let tree = Tree::from_selection(selection, &tree_inputs);
        let link_digest = compute_tree_link_digest(&tree);
        let project_inputs: Vec<(&str, &TsPackageGraph)> = named_graphs
            .iter()
            .map(|(name, graph)| (name.as_str(), graph.as_ref()))
            .collect();

        match project_stitched_graphs(&project_inputs, &tree, AnalysisHost::follows_packages(db)) {
            Ok((_, projection)) => break (named_graphs, graph_keys, link_digest, projection),
            Err(StitchError::InvalidBoundary { package, reason }) => {
                let can_retry = plans
                    .iter()
                    .find(|plan| plan.pkg.name == package)
                    .is_some_and(|plan| {
                        resolved_by_key
                            .get(&plan.key)
                            .is_some_and(|(_, from_cache)| *from_cache)
                            && !retried_packages.contains(&package)
                    });
                if !can_retry {
                    tracing::debug!(
                        target: "polint::kernel::package_graphs",
                        package = %package,
                        reason = %reason,
                        "stitched package boundary invalid; falling back to whole-program analysis"
                    );
                    return finish_fallback("invalid package boundary during stitch", &mut stats);
                }
                retried_packages.insert(package.clone());
                let Some(plan) = plans.iter().find(|plan| plan.pkg.name == package) else {
                    return finish_fallback("missing plan during cache repair", &mut stats);
                };
                match build_and_validate_single_package(
                    plan,
                    &db_ts_files,
                    &selection.resolver_config,
                    solver_budget,
                    parallel,
                ) {
                    Ok(fresh) => {
                        stats.builds += 1;
                        stats.exports += 1;
                        stats.repairs += 1;
                        if let Some(store_ref) = store.as_deref() {
                            publish_to_store(store_ref, &plan.key, &fresh, &package, &mut stats);
                        }
                        resolved_by_key.insert(plan.key, (Arc::new(fresh), false));
                    }
                    Err(error) => {
                        tracing::debug!(
                            target: "polint::kernel::package_graphs",
                            package = %package,
                            error = %error,
                            "fresh repair rebuild failed; falling back to whole-program analysis"
                        );
                        return finish_fallback("repair rebuild failed", &mut stats);
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    target: "polint::kernel::package_graphs",
                    error = %error,
                    "package-graph projection failed; falling back to whole-program analysis"
                );
                return finish_fallback("stitch projection error", &mut stats);
            }
        }
    };

    tracing::info!(
        target: "polint::kernel::package_graphs",
        packages = named_graphs.len(),
        distinct_keys = stats.distinct_keys,
        reused_duplicate_keys = stats.reused_duplicate_keys,
        hits = stats.hits,
        misses = stats.misses,
        builds = stats.builds,
        repairs = stats.repairs,
        store_puts = stats.store_puts,
        bytes_read = stats.bytes_read,
        bytes_written = stats.bytes_written,
        restore_ms = projection.restore_ms as u64,
        project_ms = projection.project_ms as u64,
        total_ms = total_started.elapsed().as_millis() as u64,
        "prepared TS package-graph projection"
    );
    #[cfg(test)]
    record_run_stats(&stats);

    Some(PreparedTsPackageGraphProjection {
        graphs: named_graphs,
        graph_keys,
        link_digest,
        projection,
    })
}
