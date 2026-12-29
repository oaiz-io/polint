#![allow(unreachable_patterns)]

//! polint: multi-language, repo-local static-analysis rules.
//!
//! Rule authors primarily use [`sdk`] and [`runner`]. Other modules are internal to this crate.

extern crate self as polint;

#[cfg(all(test, feature = "engine", target_os = "linux"))]
mod cli_allocator;

pub mod runner;
pub mod sdk;

pub use polint_macros::rule;

/// CLI entry used by the `polint` binary (`src/main.rs`).
#[cfg(feature = "engine")]
pub fn run_main() -> anyhow::Result<u8> {
    jobs::on_worker_stack(cli::run)?
}

#[cfg(feature = "engine")]
pub(crate) mod analysis;
#[allow(dead_code, unreachable_pub, unused_imports)]
pub(crate) mod analysis_api;
#[cfg(feature = "engine")]
pub(crate) mod analysis_kernel;
#[cfg(feature = "engine")]
#[allow(dead_code, unreachable_patterns, unreachable_pub, unused_imports)]
pub(crate) mod analysis_neutral;
#[cfg(feature = "engine")]
pub(crate) mod analysis_plan;
#[cfg(feature = "engine")]
pub(crate) mod baseline;
pub(crate) mod bin_codec;
#[cfg(feature = "engine")]
pub(crate) mod bounded_json;
#[cfg(feature = "engine")]
pub(crate) mod cache;
#[cfg(feature = "engine")]
pub(crate) mod cli;
#[cfg(feature = "engine")]
pub(crate) mod config;
pub(crate) mod core;
#[cfg(feature = "engine")]
pub(crate) mod corrections;
pub(crate) mod diagnostics;
#[cfg(all(test, feature = "eval"))]
#[path = "../../polint-eval/src/harness/mod.rs"]
pub(crate) mod eval;
#[cfg(feature = "engine")]
pub(crate) mod flow_models;
#[cfg(feature = "engine")]
pub(crate) mod flow_queries;
#[cfg(feature = "engine")]
pub(crate) mod frontend;
#[cfg(feature = "engine")]
#[allow(dead_code, unreachable_pub, unused_imports)]
pub(crate) mod frontend_api;
#[cfg(feature = "engine")]
pub(crate) mod frontend_repo_fs;
#[cfg(feature = "engine")]
pub(crate) mod fs;
#[cfg(feature = "engine")]
pub(crate) mod git;
#[cfg(feature = "engine")]
#[allow(dead_code, unreachable_pub, unused_imports)]
pub(crate) mod go;
#[cfg(feature = "engine")]
pub(crate) mod golden_cost;
#[cfg(feature = "engine")]
pub(crate) mod ignores;
#[allow(dead_code, unreachable_pub, unused_imports)]
pub(crate) mod internal_core;
#[cfg(feature = "engine")]
#[allow(dead_code, unreachable_pub, unused_imports)]
pub(crate) mod ir;
pub(crate) mod jobs;
#[cfg(feature = "engine")]
pub(crate) mod measure;
#[cfg(feature = "engine")]
pub(crate) mod metrics;
#[cfg(feature = "engine")]
pub(crate) mod module_graph;
pub(crate) mod path_context;
#[cfg(feature = "engine")]
pub(crate) mod policy_queries;
#[cfg(feature = "engine")]
pub(crate) mod repo_fs;
pub(crate) mod rule_error;
pub(crate) mod rule_manifest;
#[cfg(feature = "engine")]
pub(crate) mod rule_test;
pub(crate) mod snapshot_protocol;
#[cfg(feature = "engine")]
pub(crate) mod subprocess;
#[cfg(feature = "engine")]
pub(crate) mod symbol_graph;
#[cfg(feature = "engine")]
#[allow(dead_code, unreachable_pub, unused_imports)]
pub(crate) mod ts;

/// Internal surfaces for `polint-bench` (`feature = "bench"`). Not part of the supported API.
#[cfg(feature = "bench")]
pub mod _bench {
    /// Narrow surface for `polint-bench`: not a general `pub use crate::cache::*`.
    pub mod cache {
        pub use crate::cache::{Cache, stable_hash};
    }

    pub mod config {
        pub use crate::config::{LoadedConfig, load_config};
    }

    pub mod core {
        pub use crate::core::rule::run_rules;
        pub use crate::core::{AnalysisDb, Rule, RuleOptions};
    }

    pub mod fs {
        pub use crate::fs::{LoadSourcesTimings, load_analysis_files_with_timings};
    }

    pub mod go {
        use crate::cache::CacheAnalysisCache;
        use crate::core::AnalysisDb;
        use crate::diagnostics::Diagnostic;

        /// Bench entry: adapts facade [`Cache`](crate::cache::Cache) to the go frontend cache trait.
        pub fn analyze_with_options(
            db: &mut AnalysisDb,
            cache: &crate::cache::Cache,
            config_hash: &str,
            rule_hash: &str,
            parallel: bool,
        ) -> Vec<Diagnostic> {
            let cache = CacheAnalysisCache::new(cache.clone());
            crate::go::analyze_with_options(db, cache.as_ref(), config_hash, rule_hash, parallel)
        }
    }

    pub mod ts {
        use crate::cache::CacheAnalysisCache;
        use crate::core::AnalysisDb;
        use crate::diagnostics::Diagnostic;

        /// Bench entry: adapts facade [`Cache`](crate::cache::Cache) to the ts frontend cache trait.
        pub fn analyze_with_options(
            db: &mut AnalysisDb,
            cache: &crate::cache::Cache,
            config_hash: &str,
            rule_hash: &str,
            parallel: bool,
        ) -> Vec<Diagnostic> {
            let cache = CacheAnalysisCache::new(cache.clone());
            crate::ts::analyze_with_options(db, cache.as_ref(), config_hash, rule_hash, parallel)
        }
    }
    #[doc(hidden)]
    pub mod keys {
        use crate::config::LoadedConfig;
        use crate::core::{Rule, RuleOptions};
        use std::collections::BTreeMap;
        use std::collections::BTreeSet;

        #[inline]
        pub fn config_hash(config: &LoadedConfig) -> String {
            crate::cache::keys::config_hash(config)
        }

        #[inline]
        pub fn rule_hash(
            rules: &[Rule],
            enabled: Option<&BTreeSet<String>>,
            options: &BTreeMap<String, RuleOptions>,
        ) -> String {
            crate::cache::keys::rule_hash(rules, enabled, options)
        }

        #[inline]
        pub fn deterministic_rule_options(options: &RuleOptions) -> String {
            crate::cache::keys::deterministic_rule_options(options)
        }
    }
}
