//! Shared test helpers for running the analysis kernel on temporary repos.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, bail};

use crate::analysis_kernel::{AnalysisKernel, KernelInput, KernelOutput};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::cache::keys::{config_hash, rule_hash};
use crate::config::load_config;

/// Runs the analysis kernel on a repo directory with the full test pipeline and
/// returns the raw [`KernelOutput`].
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
pub(crate) fn run_kernel_for_repo_for_test(repo_root: &Path) -> anyhow::Result<KernelOutput> {
    let plan = AnalysisPlan::full_pipeline_for_test();
    run_kernel_for_repo_with_plan_for_test(repo_root, &plan)
}

/// Runs the analysis kernel on a repo directory with a caller-supplied plan and
/// returns the raw [`KernelOutput`] for focused fixture assertions that need
/// private fact access.
pub(crate) fn run_kernel_for_repo_with_plan_for_test(
    repo_root: &Path,
    plan: &AnalysisPlan,
) -> anyhow::Result<KernelOutput> {
    ensure_outside_checked_in_tree(repo_root)?;
    let loaded = load_config(repo_root)?;
    let config_digest = config_hash(&loaded);
    let rule_digest = rule_hash(&[], None, &BTreeMap::new());
    let cache = Cache::default_for_repo(repo_root, true);
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: &config_digest,
        rule_digest: &rule_digest,
        plan,
        parallel: true,
    })
}

/// A kernel run writes its analysis cache under the analysed repo. Run in place
/// on a checked-in fixture, it writes generated state into the source tree, and
/// a concurrent test copying the same fixture can read a cache file that is
/// renamed away mid-copy. Tests analyse a temp copy instead.
pub(crate) fn ensure_outside_checked_in_tree(repo_root: &Path) -> anyhow::Result<()> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace root")?
        .canonicalize()
        .context("canonicalize workspace root")?;
    let repo = repo_root
        .canonicalize()
        .with_context(|| format!("canonicalize analysed repo {}", repo_root.display()))?;
    if repo.starts_with(&workspace) && !repo.starts_with(workspace.join("target")) {
        bail!(
            "kernel test runs must analyse a temp copy, not the checked-in tree: {}",
            repo_root.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_test_helper_refuses_checked_in_tree() {
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let error = ensure_outside_checked_in_tree(crate_dir)
            .expect_err("checked-in crate directory must be rejected");
        assert!(
            error.to_string().contains("temp copy"),
            "unexpected rejection error: {error}"
        );
    }

    #[test]
    fn kernel_test_helper_runs_custom_plan_in_temp_repo() {
        let repo = tempfile::tempdir().expect("create temp repo");
        let plan = AnalysisPlan::from_capability_names_for_test(&["syntax"]);
        let output =
            run_kernel_for_repo_with_plan_for_test(repo.path(), &plan).expect("kernel run in temp");
        assert!(output.db.files().is_empty());
    }
}
