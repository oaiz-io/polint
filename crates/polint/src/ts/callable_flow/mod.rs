//! Bounded frontend callable-shape facts, projected through the semantic graph.

use crate::analysis_neutral::ids::CallSiteId;
use crate::internal_core::FunctionId;

#[cfg(feature = "lang-typescript")]
mod extract;
#[cfg(feature = "lang-typescript")]
pub(super) use extract::cannot_be_callable;
#[cfg(feature = "lang-typescript")]
pub(super) use extract::collect_callable_flows;

/// A bounded, heuristic callable flow extracted from the frontend AST. The graph
/// projection owns stable identity and solver constraints; this is not a call target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TsCallableFlow {
    pub(super) site: CallSiteId,
    pub(super) target_function: FunctionId,
    pub(super) kind: TsCallableFlowKind,
    pub(super) binding: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TsCallableFlowKind {
    Token,
    Receiver,
}

#[cfg(all(test, feature = "lang-go", feature = "lang-typescript"))]
mod tests {
    /// Callee bodies walked collecting the callable flows of a file whose one
    /// function calls itself at `self_calls` sites, counted on a one-thread
    /// pool so the walks of every pass are seen. A walk limit fails an
    /// exponential walk in bounded time.
    fn self_call_walks(self_calls: usize) -> usize {
        let calls = (0..self_calls)
            .map(|index| format!("  if (node.k === {index}) return walk(node.child{index});\n"))
            .collect::<String>();
        let source = format!("function walk(node) {{\n{calls}  return node;\n}}\nwalk({{}});\n");
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("main.js"), source).unwrap();
        let output = crate::eval::observed::run_kernel_for_repo_for_test(repo.path()).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        pool.install(|| {
            super::extract::limit_body_walks(super::extract::body_walks() + 100_000);
            let before = super::extract::body_walks();
            super::collect_callable_flows(&output.db);
            super::extract::body_walks() - before
        })
    }

    /// The callable flows of a program whose files feed each other through
    /// re-exports, required factories and returned objects. The export
    /// summaries take more than one round to settle, so every pass runs.
    fn cross_file_flows(threads: usize) -> Vec<super::TsCallableFlow> {
        let repo = tempfile::tempdir().unwrap();
        let files = [
            (
                "index.js",
                "const lib = require('./lib');\nconst make = require('./factory');\n\
                 const app = make();\napp.start(lib.helper);\nlib.run(function cb() {});\n",
            ),
            ("lib.js", "module.exports = require('./impl');\n"),
            (
                "impl.js",
                "function helper() {}\nfunction run(fn) { fn(); helper(); }\n\
                 module.exports = { helper, run };\n",
            ),
            (
                "factory.js",
                "const { run } = require('./impl');\n\
                 module.exports = function make() {\n\
                 const app = { start(fn) { fn(); run(fn); } };\n  return app;\n};\n",
            ),
            (
                "esm.mjs",
                "export { helper as h } from './impl.js';\nimport * as all from './impl.js';\n\
                 all.run(() => {});\n",
            ),
        ];
        for (path, source) in files {
            std::fs::write(repo.path().join(path), source).unwrap();
        }
        let output = crate::eval::observed::run_kernel_for_repo_for_test(repo.path()).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        pool.install(|| super::collect_callable_flows(&output.db))
    }

    /// The files are walked on as many threads as the pool has, and the
    /// flows do not depend on how many that is.
    #[test]
    fn callable_flows_do_not_depend_on_the_thread_count() {
        let serial = cross_file_flows(1);
        assert!(!serial.is_empty(), "the fixture produces callable flows");
        for threads in [2, 4, 8] {
            assert_eq!(cross_file_flows(threads), serial, "{threads} threads");
        }
    }

    /// A round of the export summaries walks only the files that read a
    /// summary the round before changed. The summaries are the ones every
    /// file walked in every round gives: along a chain of re-exports as long
    /// as the round bound reaches, one link past it, around two files that
    /// require each other, and beside files no change reaches.
    #[test]
    fn export_summaries_do_not_depend_on_which_files_a_round_walks() {
        let repo = tempfile::tempdir().unwrap();
        let files = [
            ("past.js", "module.exports = require('./a');\n"),
            ("a.js", "module.exports = require('./b');\n"),
            ("b.js", "module.exports = require('./c');\n"),
            ("c.js", "module.exports = require('./d');\n"),
            ("d.js", "function leaf() {}\nmodule.exports = { leaf };\n"),
            ("alone.js", "module.exports = { solo() {} };\n"),
            (
                "both.js",
                "const { leaf } = require('./c');\nconst { solo } = require('./alone');\n\
                 module.exports = { leaf, solo, own() {} };\n",
            ),
            // Two files that require each other.
            (
                "ring1.js",
                "const other = require('./ring2');\n\
                 module.exports = { one() {}, two: other.two };\n",
            ),
            (
                "ring2.js",
                "const other = require('./ring1');\n\
                 module.exports = { two() {}, one: other.one };\n",
            ),
            (
                "main.js",
                "require('./a').leaf();\nrequire('./past').leaf();\n\
                 require('./both').own();\nrequire('./alone').solo();\n\
                 require('./ring1').two();\n",
            ),
        ];
        for (path, source) in files {
            std::fs::write(repo.path().join(path), source).unwrap();
        }
        let output = crate::eval::observed::run_kernel_for_repo_for_test(repo.path()).unwrap();
        let (summaries, equal) =
            super::extract::export_summaries_against_walking_every_file(&output.db);
        assert!(equal, "the summaries differ from walking every file");
        // `d`, `c`, `b`, `a`, `alone`, `both` and the ring of two; `past` is
        // one round too far.
        assert_eq!(summaries, 8);
    }

    /// A function that calls itself at `k` sites is not walked once per path
    /// through its call tree, about `k^d` walks for `d` levels of nesting,
    /// and not even once per level before keying starts: a recursive call is
    /// keyed from the start, so each level walks the body a bounded number of
    /// times and a further self-call adds a bounded number of walks.
    #[test]
    fn a_recursive_function_is_walked_a_bounded_number_of_times_per_level() {
        for self_calls in [1, 2, 4, 8] {
            let walks = self_call_walks(self_calls);
            assert!(walks > 0, "the self-call is followed into the callee body");
            assert!(
                walks <= 64 * (self_calls + 1),
                "{self_calls} self-calls walked {walks} callee bodies"
            );
        }
    }
}
