//! Go (tree-sitter) frontend: discover Go files, parse in parallel, merge facts and
//! parser diagnostics into a host [`crate::analysis_api::FactDatabase`], with optional
//! disk cache via [`crate::analysis_api::AnalysisCache`].

#[cfg(feature = "lang-go")]
mod adapter;
mod embedded_cache;
pub mod error;
pub(crate) mod flow;
pub(crate) mod flow_models;
mod frontend;
#[cfg(feature = "lang-go")]
mod grammar;
mod hash;
pub mod lifecycle;
mod local_db;
#[cfg(feature = "lang-go")]
mod mir;
pub(crate) mod model_files;
pub mod module_graph;
mod process_runner;
pub(crate) mod route_models;
pub(crate) mod rta;
#[cfg(feature = "lang-go")]
#[doc(hidden)]
pub use mir::{lower_go_mir, lower_go_mir_by_file};
pub mod semantic;
pub mod semantic_graph;
mod stable_key;
pub mod symbol_graph;
mod syntax_store;

#[cfg(all(test, feature = "lang-go"))]
mod test_cache;
#[cfg(all(test, feature = "lang-go"))]
mod tests;
pub(crate) mod typed_calls;

use crate::frontend_repo_fs as repo_fs;

/// Re-export for `polint::_bench::go`; production callers use the plan-aware entrypoint.
#[cfg(feature = "lang-go")]
#[allow(unreachable_pub, unused_imports)]
pub use adapter::analyze_with_options;
#[cfg(all(test, feature = "lang-go"))]
pub(crate) use adapter::{analyze, analyze_with_cache};
#[cfg(feature = "lang-go")]
#[allow(unused_imports)]
pub(crate) use adapter::{
    analyze_files_with_plan_options_and_cache_stats, analyze_with_plan_options,
    analyze_with_plan_options_and_cache_stats,
};
pub use frontend::{FAMILY_GO, GO_FRONTEND_PROFILE, GoFrontend};
pub use lifecycle::{
    GoAnalysisConfig, GoLifecycleError, GoWorkspaceEnv, go_files, go_work_covers_module_roots,
    workspace_env,
};
pub use syntax_store::{GO_SYNTAX_STORE_FAMILY, GoSyntaxStore};
