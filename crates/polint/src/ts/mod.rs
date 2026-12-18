//! TypeScript / JavaScript (Oxc) frontend: discover TS/JS files, parse in parallel,
//! merge facts and parser diagnostics into a host [`crate::analysis_api::FactDatabase`],
//! with optional disk cache via [`crate::analysis_api::AnalysisCache`].

#[cfg(feature = "lang-typescript")]
mod adapter;
#[cfg(not(feature = "lang-typescript"))]
mod unavailable;
#[cfg(not(feature = "lang-typescript"))]
pub use unavailable::semantic_graph;
pub mod binding;
pub(crate) mod constraints;
pub mod error;
mod frontend;
mod hash;
pub mod ids;
pub mod inventory;
mod local_db;
#[cfg(feature = "lang-typescript")]
mod mir;
pub mod module_graph;
#[cfg(feature = "lang-typescript")]
#[doc(hidden)]
pub use mir::lower_ts_mir;
#[cfg(feature = "lang-typescript")]
mod nesting;
pub mod object_model;
#[cfg(feature = "lang-typescript")]
pub mod parse;
pub mod points_to;
use crate::frontend_repo_fs as repo_fs;
pub mod scope;
#[cfg(feature = "lang-typescript")]
mod sealed_bindings;
#[cfg(feature = "lang-typescript")]
pub mod semantic_graph;
pub(crate) mod semantic_graph_build;
#[cfg(feature = "lang-typescript")]
pub mod spans;
#[cfg(feature = "lang-typescript")]
pub mod symbol_graph;
pub mod syntax_store;
pub(crate) mod tsconfig_chain;
pub(crate) mod types;

use std::cell::RefCell;
use std::sync::Arc;

use crate::internal_core::{StableKeyId, StableKeyInterner};

#[cfg(all(test, feature = "lang-typescript"))]
mod test_cache;
#[cfg(all(test, feature = "lang-typescript"))]
mod tests;
// `direct_call_tests` runs the full test pipeline, which requires both languages.
#[cfg(all(test, feature = "lang-go", feature = "lang-typescript"))]
mod direct_call_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod exact_claim_soundness_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod method_call_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod package_graph_composition_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod package_graph_corrections_tests;

thread_local! {
    static FRONTEND_STABLE_KEYS: RefCell<Option<StableKeyInterner>> = const { RefCell::new(None) };
}

struct FrontendStableKeysGuard {
    previous: Option<StableKeyInterner>,
}

impl Drop for FrontendStableKeysGuard {
    fn drop(&mut self) {
        FRONTEND_STABLE_KEYS.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

pub fn with_frontend_stable_keys<T>(
    interner: &StableKeyInterner,
    operation: impl FnOnce() -> T,
) -> T {
    let previous = FRONTEND_STABLE_KEYS.with(|slot| slot.replace(Some(interner.clone())));
    let _guard = FrontendStableKeysGuard { previous };
    operation()
}

pub fn intern_frontend_stable_key(key: String) -> StableKeyId {
    FRONTEND_STABLE_KEYS.with(|slot| {
        slot.borrow()
            .as_ref()
            .expect("TS frontend extraction requires a stable-key interner")
            .intern(key)
    })
}

pub fn resolve_frontend_stable_key(key: StableKeyId) -> Arc<str> {
    FRONTEND_STABLE_KEYS.with(|slot| {
        slot.borrow()
            .as_ref()
            .expect("TS frontend extraction requires a stable-key interner")
            .resolve(key)
    })
}

#[cfg(feature = "lang-typescript")]
pub use parse::{PARSER_RECOVERY_CONSTRUCT, parse_ts_file};

pub use crate::analysis_api::{anonymous_callable_name, is_anonymous_callable_name};
/// Re-export for `polint::_bench::ts`; production callers use the plan-aware entrypoint.
#[cfg(feature = "lang-typescript")]
#[allow(unreachable_pub, unused_imports)]
pub use adapter::analyze_with_options;
#[cfg(feature = "lang-typescript")]
#[allow(unused_imports)]
pub use adapter::{
    DYNAMIC_IMPORT_SPECIFIER, analyze_files_with_plan_options_and_cache_stats,
    analyze_with_plan_options, analyze_with_plan_options_and_cache_stats, class_callable_name,
};
#[cfg(all(test, feature = "lang-typescript"))]
pub(crate) use adapter::{analyze, analyze_with_cache};
#[cfg(feature = "lang-typescript")]
pub(crate) use adapter::{class_method_function_span, object_method_function_span};

pub use frontend::{FAMILY_TYPESCRIPT_JAVASCRIPT, TS_FRONTEND_PROFILE, TsJsFrontend};
pub use syntax_store::{TS_SYNTAX_STORE_FAMILY, TsSyntaxStore};

#[cfg(test)]
mod repo_fs_alias_tests {
    use super::repo_fs;

    #[test]
    fn ts_frontend_repo_fs_alias_reads_bounded_manifest_and_enforces_limits() {
        let repo = tempfile::tempdir().expect("tempdir");
        std::fs::write(repo.path().join("package.json"), r#"{"name":"app"}"#)
            .expect("write package.json");

        assert!(repo_fs::repo_file_exists(repo.path(), "package.json"));
        let text = repo_fs::read_repo_file_to_string_with_limit(
            repo.path(),
            "package.json",
            repo_fs::TOPOLOGY_MANIFEST_MAX_BYTES,
        )
        .expect("read package.json");
        assert_eq!(text, r#"{"name":"app"}"#);

        let oversized =
            repo_fs::read_repo_file_to_string_with_limit(repo.path(), "package.json", 4)
                .unwrap_err();
        assert!(matches!(
            oversized,
            repo_fs::RepoFileReadError::TooLarge { max_bytes: 4 }
        ));
        assert_eq!(
            oversized.stable_reason(),
            "file exceeds topology input size limit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ts_frontend_repo_fs_alias_rejects_symlink_escape() {
        let repo = tempfile::tempdir().expect("repo");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("package.json"), r#"{"name":"outside"}"#)
            .expect("write outside package.json");
        std::os::unix::fs::symlink(
            outside.path().join("package.json"),
            repo.path().join("package.json"),
        )
        .expect("symlink package.json");

        let err = repo_fs::read_repo_file_to_string_with_limit(
            repo.path(),
            "package.json",
            repo_fs::TOPOLOGY_MANIFEST_MAX_BYTES,
        )
        .unwrap_err();
        assert!(matches!(err, repo_fs::RepoFileReadError::EscapesRepo));
        assert!(!repo_fs::repo_file_exists(repo.path(), "package.json"));
    }
}
