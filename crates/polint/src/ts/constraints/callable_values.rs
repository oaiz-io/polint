//! Callable constructs exercised through the kernel and value-flow lowering.

use std::collections::{BTreeMap, BTreeSet};

use crate::analysis_api::FunctionFact;
use crate::analysis_neutral::calls::facts::{CallPrecision, CallTargetStatus};

/// A class *is* its constructor callable: a call in a `constructor(){}` body
/// belongs to the class function, at every boundary that can disagree — the
/// MIR body owner recorded on the call site, and the caller of each refined
/// edge (the `fun2fun` mirror). Members that own their own body in the same
/// model — methods, static blocks, field initializers, nested closures —
/// must keep their attribution, so they are asserted as controls here.
#[test]
fn class_constructor_bodies_are_owned_by_the_class_function() {
    // (source, unique call snippet, owning function text, resolved target text)
    let cases: &[(&str, &str, &str, &str)] = &[
        // micro/classes: `f1()` in `class C1`'s constructor.
        (
            "function f1() {}\nclass C1 {\n    constructor() {\n        f1();\n    }\n}\nnew C1;\n",
            "f1();",
            "class C1 {\n    constructor() {\n        f1();\n    }\n}",
            "function f1() {}",
        ),
        // micro/private: a private field's callable, invoked in the constructor.
        (
            "class C {\n    #foo = () => {};\n    constructor() {\n        this.#foo();\n    }\n}\nnew C();\n",
            "this.#foo();",
            "class C {\n    #foo = () => {};\n    constructor() {\n        this.#foo();\n    }\n}",
            "() => {}",
        ),
        // micro/super: `super.m()` in a subclass constructor.
        (
            "class A {\n    m() {}\n}\nclass B extends A {\n    constructor() {\n        super.m();\n    }\n}\nnew B();\n",
            "super.m();",
            "class B extends A {\n    constructor() {\n        super.m();\n    }\n}",
            "m() {}",
        ),
        // micro/super: `super(callback)` flows into the superclass constructor,
        // whose body's calls belong to the *superclass* function.
        (
            "class A {\n    constructor(x) {\n        x();\n    }\n}\nclass B extends A {\n    constructor() {\n        super(() => {});\n    }\n}\nnew B();\n",
            "x();",
            "class A {\n    constructor(x) {\n        x();\n    }\n}",
            "() => {}",
        ),
        // micro/super5: a class *expression* returned from a function, whose
        // constructor immediately invokes a nested arrow.
        (
            "class A {\n    m() {}\n}\nfunction b() {\n    return class B extends A {\n        constructor() {\n            super();\n            (() => { super.m(); })();\n        }\n    };\n}\nnew (b())();\n",
            "() => { super.m(); })()",
            "class B extends A {\n        constructor() {\n            super();\n            (() => { super.m(); })();\n        }\n    }",
            "() => { super.m(); }",
        ),
        // Control: a method body keeps its own owner.
        (
            "function f1() {}\nclass C {\n    m() {\n        f1();\n    }\n}\nnew C().m();\n",
            "f1();",
            "m() {\n        f1();\n    }",
            "function f1() {}",
        ),
        // Control: a static block is its own function.
        (
            "function f1() {}\nclass C {\n    static {\n        f1();\n    }\n}\n",
            "f1();",
            "static {\n        f1();\n    }",
            "function f1() {}",
        ),
        // Control: a field initializer is its own function.
        (
            "function f1() {}\nclass C {\n    p = (f1(), 1);\n}\nnew C();\n",
            "f1(), 1",
            "p = (f1(), 1);",
            "function f1() {}",
        ),
        // Control: a closure nested in a constructor owns its own body.
        (
            "function f1() {}\nclass C {\n    constructor() {\n        const g = () => {\n            f1();\n        };\n        g();\n    }\n}\nnew C();\n",
            "f1();",
            "() => {\n            f1();\n        }",
            "function f1() {}",
        ),
        // Control: the constructor of a class *expression* bound to a variable.
        (
            "function f1() {}\nconst C = class {\n    constructor() {\n        f1();\n    }\n};\nnew C();\n",
            "f1();",
            "class {\n    constructor() {\n        f1();\n    }\n}",
            "function f1() {}",
        ),
    ];
    for (source, call, caller_text, target_text) in cases {
        assert_eq!(
            source.matches(call).count(),
            1,
            "call snippet {call:?} must be unique in {source}"
        );
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("main.js"), source).unwrap();
        let output =
            crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
                .unwrap();
        let text = |function: &FunctionFact| {
            source[function.span.start_byte as usize..function.span.end_byte as usize].to_string()
        };
        let functions = output
            .db
            .functions()
            .iter()
            .map(|function| (function.id, function))
            .collect::<BTreeMap<_, _>>();
        let start = source.find(call).unwrap() as u32;
        // `f()` and `f()()` share a start; take the outermost call that still
        // fits inside the snippet.
        let site = output
            .db
            .call_sites()
            .iter()
            .filter(|site| {
                site.span.start_byte == start && site.span.end_byte <= start + call.len() as u32
            })
            .max_by_key(|site| site.span.end_byte)
            .unwrap_or_else(|| panic!("no call site for {call:?} in {source}"));
        assert_eq!(
            text(functions[&site.caller]),
            *caller_text,
            "call site owner for {call:?} in {source}"
        );
        let resolved = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.site == site.id && edge.status == CallTargetStatus::Resolved)
            .filter_map(|edge| {
                Some((
                    text(functions.get(&edge.caller)?),
                    text(functions.get(&edge.target_function?)?),
                ))
            })
            .collect::<BTreeSet<_>>();
        assert!(
            resolved.contains(&(caller_text.to_string(), target_text.to_string())),
            "expected {caller_text:?} -> {target_text:?} for {call:?} in {source}, got {resolved:?}"
        );
        // Owner equality: no refined edge for this site may claim a different
        // caller. A second owner is a false positive in the fun2fun mirror.
        assert!(
            resolved.iter().all(|(caller, _)| caller == caller_text),
            "one owner per call site; got {resolved:?} for {call:?} in {source}"
        );
    }
}

/// Collections and callbacks of built-ins are answered through platform
/// models: the target is a conservative candidate. Array iteration,
/// destructuring and a returned parameter are described by the value flow,
/// which answers them on the exact tier, under the assumptions it names.
#[test]
fn callable_models_reach_the_shared_solver_on_the_tier_that_describes_them() {
    use CallPrecision::{Conservative, Exact};
    let cases = [
        (
            "const list = [target]; for (const callable of list) { callable(); }",
            Exact,
        ),
        (
            "const box = { method: target }; const { method: callable } = box; callable();",
            Exact,
        ),
        (
            "function pass(fn) { return fn; } const callable = pass(target); callable();",
            Exact,
        ),
        (
            "const list = new Set([target]); for (const callable of list) { callable(); }",
            Conservative,
        ),
        (
            "const list = [target]; list.forEach(callable => callable());",
            Conservative,
        ),
        (
            "Promise.resolve(target).then(callable => callable());",
            Conservative,
        ),
        (
            "const box = { nested: { method: target } }; const { nested: { method: callable } } = box; callable();",
            Exact,
        ),
        (
            "function* sequence() { yield target; } for (const callable of sequence()) { callable(); }",
            Conservative,
        ),
    ];
    for (suffix, precision) in cases {
        let repo = tempfile::tempdir().unwrap();
        let source = format!("function target() {{}} function decoy() {{}} {suffix}");
        std::fs::write(repo.path().join("main.js"), &source).unwrap();
        let output =
            crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
                .unwrap();
        let target = output
            .db
            .functions()
            .iter()
            .find(|function| function.name == "target")
            .unwrap();
        let start = source.rfind("callable()").unwrap() as u32;
        let site = output
            .db
            .call_sites()
            .iter()
            .find(|site| site.span.start_byte == start)
            .unwrap();
        let edges = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.site == site.id && edge.status == CallTargetStatus::Resolved)
            .collect::<Vec<_>>();
        assert_eq!(
            edges
                .iter()
                .filter_map(|edge| edge.target_function)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([target.id]),
            "{suffix}"
        );
        assert!(
            edges.iter().all(|edge| edge.precision == precision),
            "{suffix}: {edges:?}"
        );
        assert!(
            edges
                .iter()
                .all(|edge| (edge.precision == Exact) != edge.assumptions.is_empty()),
            "{suffix}: an exact edge names its assumptions: {edges:?}"
        );
    }
}

#[test]
fn invocation_results_do_not_inherit_the_callee_function() {
    for source in [
        "const callable = (() => 0)(); callable();",
        "const callable = (function make() { return 0; })(); callable();",
        "function target() {} const list = [target]; function invoke(target) { const values = [target]; for (const callable of values) callable(); } invoke(0);",
    ] {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("main.js"), source).unwrap();
        let output =
            crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
                .unwrap();
        let start = source.rfind("callable()").unwrap() as u32;
        let site = output
            .db
            .call_sites()
            .iter()
            .find(|site| site.span.start_byte == start)
            .unwrap();
        assert!(
            output
                .db
                .refined_call_edges()
                .iter()
                .all(|edge| { edge.site != site.id || edge.status != CallTargetStatus::Resolved }),
            "an opaque or non-callable result must remain unresolved: {source}"
        );
    }
}

#[test]
fn module_callable_shapes_reuse_resolved_import_facts() {
    let cases = [
        (
            "main.js",
            "const { target: callable } = require('./helper.js'); callable();",
            "helper.js",
            "function target() {} exports.target = target;",
        ),
        (
            "main.mjs",
            "import { target as callable } from './helper.mjs'; callable();",
            "helper.mjs",
            "export function target() {}",
        ),
        (
            "main.js",
            "const __importDefault = mod => mod && mod.__esModule ? mod : { default: mod }; const helper = __importDefault(require('./helper.js')); const callable = helper.default; callable();",
            "helper.js",
            "function target() {} module.exports = target;",
        ),
    ];
    for (main_path, source, helper_path, helper_source) in cases {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(main_path), source).unwrap();
        std::fs::write(repo.path().join(helper_path), helper_source).unwrap();
        let output =
            crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
                .unwrap();
        let target = output
            .db
            .functions()
            .iter()
            .find(|function| function.name == "target")
            .unwrap();
        let main = output
            .db
            .files()
            .iter()
            .find(|file| file.relative_path == main_path)
            .unwrap();
        let start = source.rfind("callable()").unwrap() as u32;
        let site = output
            .db
            .call_sites()
            .iter()
            .find(|site| site.file == main.id && site.span.start_byte == start)
            .unwrap();
        assert!(
            output.db.refined_call_edges().iter().any(|edge| {
                edge.site == site.id
                    && edge.target_function == Some(target.id)
                    && edge.status == CallTargetStatus::Resolved
            }),
            "imported callable must resolve: {source}"
        );
    }
}

/// The CommonJS default-interop preamble TypeScript and Babel emit is two
/// things at once: a callable the file itself declares (so calls *to*
/// `__importDefault(...)` resolve to it), and a wrapper over the module it
/// receives (so reads *through* it resolve). Which wrapper shape applies is
/// decided by the wrapped module — an ESM-marked module with `exports.default`
/// passes through, a bare `module.exports = fn` is wrapped as `{ default: fn }`.
#[test]
fn commonjs_default_interop_helper_and_wrapper_shapes_resolve() {
    const HELPER: &str = "var __importDefault = (this && this.__importDefault) || function (mod) {\n    return (mod && mod.__esModule) ? mod : { \"default\": mod };\n};\n";
    const HELPER_TEXT: &str =
        "function (mod) {\n    return (mod && mod.__esModule) ? mod : { \"default\": mod };\n}";
    // (main tail after the helper preamble, helper module source, call snippet, target text)
    let cases: &[(&str, &str, &str, &str)] = &[
        // The helper call itself — client4/client5's `__importDefault(require(…))`.
        (
            "const lib = __importDefault(require('./helper.js'));\n",
            "function target() {}\nmodule.exports = target;\n",
            "__importDefault(require('./helper.js'))",
            HELPER_TEXT,
        ),
        // Marked ESM default: the helper forwards the namespace unchanged.
        (
            "const lib = __importDefault(require('./helper.js'));\nlib.default();\n",
            "Object.defineProperty(exports, \"__esModule\", { value: true });\nexports.default = function foo() {};\n",
            "lib.default()",
            "function foo() {}",
        ),
        // Unmarked CommonJS callable: the helper wraps it as `{ default: mod }`.
        (
            "const lib = __importDefault(require('./helper.js'));\nlib.default();\n",
            "function target() {}\nmodule.exports = target;\n",
            "lib.default()",
            "function target() {}",
        ),
    ];
    for (tail, helper_source, call, target_text) in cases {
        let source = format!("{HELPER}{tail}");
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("main.js"), &source).unwrap();
        std::fs::write(repo.path().join("helper.js"), helper_source).unwrap();
        let output =
            crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
                .unwrap();
        let sources = BTreeMap::from([("main.js", source.as_str()), ("helper.js", *helper_source)]);
        let paths = output
            .db
            .files()
            .iter()
            .map(|file| (file.id, file.relative_path.clone()))
            .collect::<BTreeMap<_, _>>();
        let text = |function: &FunctionFact| {
            let path = paths.get(&function.file).expect("function file");
            sources[path.as_str()]
                [function.span.start_byte as usize..function.span.end_byte as usize]
                .to_string()
        };
        let functions = output
            .db
            .functions()
            .iter()
            .map(|function| (function.id, function))
            .collect::<BTreeMap<_, _>>();
        let main = output
            .db
            .files()
            .iter()
            .find(|file| file.relative_path == "main.js")
            .unwrap();
        let start = source.find(call).unwrap() as u32;
        let site = output
            .db
            .call_sites()
            .iter()
            .filter(|site| {
                site.file == main.id
                    && site.span.start_byte == start
                    && site.span.end_byte <= start + call.len() as u32
            })
            .max_by_key(|site| site.span.end_byte)
            .unwrap_or_else(|| panic!("no call site for {call:?} in {source}"));
        let targets = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.site == site.id && edge.status == CallTargetStatus::Resolved)
            .filter_map(|edge| Some(text(functions.get(&edge.target_function?)?)))
            .collect::<BTreeSet<_>>();
        assert!(
            targets.contains(*target_text),
            "expected {target_text:?} for {call:?} in {source}, got {targets:?}"
        );
    }

    // Negative controls: a guard whose branches are not literal callables
    // binds nothing, and a shadowing parameter must not reach the module's
    // helper.
    for (source, call) in [
        (
            format!(
                "{HELPER}function use(__importDefault) {{\n    __importDefault();\n}}\nuse(0);\n"
            ),
            "__importDefault();",
        ),
        (
            "const maybe = (globalThis.a && globalThis.b) || globalThis.c;\nmaybe();\n".to_string(),
            "maybe()",
        ),
    ] {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("main.js"), &source).unwrap();
        let output =
            crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
                .unwrap();
        let start = source.find(call).unwrap() as u32;
        let site = output
            .db
            .call_sites()
            .iter()
            .find(|site| site.span.start_byte == start)
            .unwrap_or_else(|| panic!("no call site for {call:?} in {source}"));
        assert!(
            output
                .db
                .refined_call_edges()
                .iter()
                .all(|edge| { edge.site != site.id || edge.status != CallTargetStatus::Resolved }),
            "a shadowed or non-callable guard must stay unresolved: {source}"
        );
    }
}

/// Resolved-target texts for the unique call site starting at `call` in
/// `main.ts`, or `main.js` when there is no `main.ts`. Returning the whole set (not a membership check) makes every
/// fixture below a precision control too: an extra target fails the same way
/// a missing one does.
fn resolved_targets_at(files: &[(&str, &str)], call: &str) -> BTreeSet<String> {
    targets_at(files, call, false)
}

/// The targets a site claims as its complete answer: its exact and
/// conservative edges, or none when the solve marks the site open to values
/// from outside.
fn complete_targets_at(files: &[(&str, &str)], call: &str) -> BTreeSet<String> {
    targets_at(files, call, true)
}

fn target_tiers_at(
    files: &[(&str, &str)],
    call: &str,
) -> BTreeMap<String, crate::analysis_neutral::calls::facts::ClaimTier> {
    let repo = tempfile::tempdir().unwrap();
    for (name, body) in files {
        std::fs::write(repo.path().join(name), body).unwrap();
    }
    let sources = files.iter().copied().collect::<BTreeMap<_, _>>();
    let main_path = if sources.contains_key("main.ts") {
        "main.ts"
    } else {
        "main.js"
    };
    let source = sources[main_path];
    assert_eq!(
        source.matches(call).count(),
        1,
        "call snippet {call:?} must be unique in {source}"
    );
    let output =
        crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path()).unwrap();
    let paths = output
        .db
        .files()
        .iter()
        .map(|file| (file.id, file.relative_path.clone()))
        .collect::<BTreeMap<_, _>>();
    let functions = output
        .db
        .functions()
        .iter()
        .map(|function| (function.id, function))
        .collect::<BTreeMap<_, _>>();
    let main = output
        .db
        .files()
        .iter()
        .find(|file| file.relative_path == main_path)
        .unwrap();
    let start = source.find(call).unwrap() as u32;
    let site = output
        .db
        .call_sites()
        .iter()
        .filter(|site| {
            site.file == main.id
                && site.span.start_byte == start
                && site.span.end_byte <= start + call.len() as u32
        })
        .max_by_key(|site| site.span.end_byte)
        .unwrap_or_else(|| panic!("no call site for {call:?} in {source}"));
    let mut tiers = BTreeMap::new();
    for edge in output
        .db
        .refined_call_edges()
        .iter()
        .filter(|edge| edge.site == site.id && edge.status == CallTargetStatus::Resolved)
    {
        let Some(target) = edge.target_function.and_then(|id| functions.get(&id)) else {
            continue;
        };
        let Some(path) = paths.get(&target.file) else {
            continue;
        };
        let body = sources[path.as_str()];
        let text = body[target.span.start_byte as usize..target.span.end_byte as usize].to_string();
        tiers
            .entry(text)
            .and_modify(
                |tier: &mut crate::analysis_neutral::calls::facts::ClaimTier| {
                    *tier = (*tier).min(edge.precision.tier());
                },
            )
            .or_insert_with(|| edge.precision.tier());
    }
    tiers
}

fn targets_at(files: &[(&str, &str)], call: &str, complete_only: bool) -> BTreeSet<String> {
    let repo = tempfile::tempdir().unwrap();
    for (name, body) in files {
        std::fs::write(repo.path().join(name), body).unwrap();
    }
    let sources = files.iter().copied().collect::<BTreeMap<_, _>>();
    let main_path = if sources.contains_key("main.ts") {
        "main.ts"
    } else {
        "main.js"
    };
    let source = sources[main_path];
    assert_eq!(
        source.matches(call).count(),
        1,
        "call snippet {call:?} must be unique in {source}"
    );
    let output =
        crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path()).unwrap();
    let paths = output
        .db
        .files()
        .iter()
        .map(|file| (file.id, file.relative_path.clone()))
        .collect::<BTreeMap<_, _>>();
    let functions = output
        .db
        .functions()
        .iter()
        .map(|function| (function.id, function))
        .collect::<BTreeMap<_, _>>();
    let main = output
        .db
        .files()
        .iter()
        .find(|file| file.relative_path == main_path)
        .unwrap();
    let start = source.find(call).unwrap() as u32;
    // `arr.reduce(fn)` and `arr.reduce(fn)()` share a start byte; the snippet
    // names the outermost call that fits inside it.
    let site = output
        .db
        .call_sites()
        .iter()
        .filter(|site| {
            site.file == main.id
                && site.span.start_byte == start
                && site.span.end_byte <= start + call.len() as u32
        })
        .max_by_key(|site| site.span.end_byte)
        .unwrap_or_else(|| panic!("no call site for {call:?} in {source}"));
    let open = output.db.refined_call_edges().iter().any(|edge| {
        edge.site == site.id
            && matches!(
                edge.reason,
                Some(crate::analysis_neutral::calls::facts::UnresolvedCallReason::Inflow(_))
            )
    });
    if complete_only && open {
        return BTreeSet::new();
    }
    output
        .db
        .refined_call_edges()
        .iter()
        .filter(|edge| edge.site == site.id && edge.status == CallTargetStatus::Resolved)
        .filter(|edge| {
            !complete_only
                || matches!(
                    edge.precision.tier(),
                    crate::analysis_neutral::calls::facts::ClaimTier::Exact
                        | crate::analysis_neutral::calls::facts::ClaimTier::Conservative
                )
        })
        .filter_map(|edge| {
            let target = functions.get(&edge.target_function?)?;
            let body = sources[paths.get(&target.file)?.as_str()];
            Some(body[target.span.start_byte as usize..target.span.end_byte as usize].to_string())
        })
        .collect()
}

/// One residual fixture: the source files, the call snippet naming a site in
/// `main.js`, and the exact resolved target texts at that site.
type ResidualFixture<'a> = (&'a [(&'a str, &'a str)], &'a str, &'a [&'a str]);

/// The residual value-flow repairs, one fixture each, asserting the exact
/// resolved target set at a single call site.
#[test]
fn residual_value_flow_fixtures_resolve_exactly() {
    let cases: &[ResidualFixture<'_>] = &[
        // A call site's span absorbs the callee's grouping parentheses, so a
        // model row keyed on the bare Oxc call span must still find it.
        (
            &[(
                "main.js",
                "const creator = (() => ({val: () => {}}));\nvar x = ( creator());\nconst q = \"val\";\n(x[q] ());\n",
            )],
            "( creator())",
            &["() => ({val: () => {}})"],
        ),
        // …and the object that call returns flows into `x`, so the computed
        // constant-key call resolves.
        (
            &[(
                "main.js",
                "const creator = (() => ({val: () => {}}));\nvar x = ( creator());\nconst q = \"val\";\n(x[q] ());\n",
            )],
            "(x[q] ())",
            &["() => {}"],
        ),
        // A returned object is as reachable inside one module as across a
        // `require` boundary.
        (
            &[(
                "main.js",
                "function make() { return {m: () => {}}; }\nmake().m();\n",
            )],
            "make().m()",
            &["() => {}"],
        ),
        // `reduce` with no initial value over a single-element array returns
        // that element without ever calling the reducer.
        (
            &[("main.js", "[() => { return 1; }].reduce(() => void 0)();\n")],
            "[() => { return 1; }].reduce(() => void 0)()",
            &["() => { return 1; }"],
        ),
        // …and over an empty array it returns the initial value.
        (
            &[(
                "main.js",
                "[].reduce(() => void 0, () => { return 2; })();\n",
            )],
            "[].reduce(() => void 0, () => { return 2; })()",
            &["() => { return 2; }"],
        ),
        // `new` on a callable *value*, not a class name.
        (
            &[("main.js", "var F = function () {};\nlet t = new F;\n")],
            "new F",
            &["function () {}"],
        ),
        // A native collection callback reached by value: the array literal's
        // elements flow into the parameter of the arrow the caller passed.
        (
            &[(
                "main.js",
                "function doit(f) {\n    [() => { return 3; }].forEach(f);\n}\ndoit(g => g());\n",
            )],
            "g()",
            &["() => { return 3; }"],
        ),
        // A class is a callable value: `exports.default = T` exports its
        // constructor, so `new lib.default()` reaches the class.
        (
            &[
                (
                    "main.js",
                    "const lib = require('./lib.js');\nnew lib.default();\n",
                ),
                ("lib.js", "class T {}\nexports.default = T;\n"),
            ],
            "new lib.default()",
            &["class T {}"],
        ),
    ];
    for (files, call, expected) in cases {
        assert_eq!(
            resolved_targets_at(files, call),
            expected
                .iter()
                .map(|text| (*text).to_string())
                .collect::<BTreeSet<_>>(),
            "{call:?} in {}",
            files[0].1
        );
    }

    // Negative controls: nothing may be invented where the value is unknown.
    for (files, call) in [
        // Reducing an empty array with no initial value throws at runtime.
        // The reducer returns a *callable*: with a non-callable return this
        // control passed no matter what the model did with the reducer.
        (
            [("main.js", "[].reduce(() => () => 0)();\n")],
            "[].reduce(() => () => 0)()",
        ),
        // A non-callable element and a non-callable reducer result.
        (
            [("main.js", "[1].reduce(() => 0)();\n")],
            "[1].reduce(() => 0)()",
        ),
        // `new` on an unknown value.
        ([("main.js", "new Unknown();\n")], "new Unknown()"),
        // A collection callback that is not callable here.
        (
            [(
                "main.js",
                "function doit(f) {\n    [() => { return 3; }].forEach(f);\n}\ndoit(0);\nfunction other(g) { g(); }\n",
            )],
            "g()",
        ),
    ] {
        assert!(
            resolved_targets_at(&files, call).is_empty(),
            "{call:?} must stay unresolved in {}",
            files[0].1
        );
    }
}

/// Jelly names an object shorthand method by its key *contents*: the function
/// span of `{ "m"() {} }` starts at `m`, not at the opening quote. The
/// FunctionFact, the MIR body and the model rows must all use that span or
/// the edge is scored against a function the oracle does not have.
#[test]
fn string_keyed_object_method_span_starts_at_the_key_contents() {
    let source = "const o = { \"m\"() {} };\no.m();\n";
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join("main.js"), source).unwrap();
    let output =
        crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path()).unwrap();
    let method = output
        .db
        .functions()
        .iter()
        .find(|function| {
            source[function.span.start_byte as usize..function.span.end_byte as usize]
                .ends_with("() {}")
        })
        .expect("the shorthand method has a function fact");
    assert_eq!(
        method.span.start_byte as usize,
        source.find("m\"() {}").unwrap(),
        "span must start at the key contents, not the quote"
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", source)], "o.m()"),
        BTreeSet::from(["m\"() {}".to_string()])
    );
}

#[test]
fn recovered_parse_does_not_seed_callable_shape_models() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join("main.js"), "function target() {} const list = [target]; for (const callable of list) callable(); const = broken;").unwrap();
    let output =
        crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path()).unwrap();
    assert!(
        output
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "parser/ts")
    );
    let interner = output.db.stable_key_interner();
    assert!(output.db.semantic_constraints().iter().all(|constraint| {
        !interner
            .resolve(constraint.stable_key)
            .contains("callable_shape")
    }));
}
/// A valid but *uncalled* self-recursive object method must not take the
/// process down. The all-callable return-summary pass walks every callable
/// the file declares, so it reaches `f` even though nothing invokes it, and
/// the read-only `object_targets_from_call` ->
/// `object_targets_from_return_expression` chain follows `o.f()` back into
/// `f` forever. The `&mut self` `invocation_depth` counter cannot bound that
/// chain because every hop on it borrows `&self`.
///
/// Runs the analysis in a child process: a stack overflow aborts with
/// SIGABRT rather than unwinding, so an in-process assertion would be killed
/// alongside the regression it is meant to report.
#[test]
fn recursive_object_methods_do_not_abort_analysis() {
    const CHILD_SOURCE: &str = "POLINT_RECURSIVE_CALLABLE_CHILD_SOURCE";
    if let Ok(source) = std::env::var(CHILD_SOURCE) {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("main.js"), source).unwrap();
        crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
            .expect("the kernel completes over a recursive callable shape");
        return;
    }
    for source in [
        // Direct self-recursion through the receiver the method lives on.
        "const o = { f() { return o.f(); } };\n",
        // Two-object mutual recursion.
        "const a = { f() { return b.g(); } };\nconst b = { g() { return a.f(); } };\n",
        // A deeper three-object cycle, so a fixed small depth cap that merely
        // happens to clear the two-object shape still fails here.
        "const a = { f() { return b.g(); } };\nconst b = { g() { return c.h(); } };\nconst c = { h() { return a.f(); } };\n",
        // The cycle closes through a returned local rather than a direct call.
        "const o = { f() { const next = o.f(); return next; } };\n",
        // Reading the *shape* of the returned value takes the second,
        // read-only cycle: `object_targets_from_call` follows `f`'s returned
        // call back into `f` looking for the object `x` would be.
        "const o = { f() { return o.f(); } };\nconst x = o.f();\nx.m();\n",
    ] {
        let child = std::process::Command::new(
            std::env::current_exe().expect("the running test binary"),
        )
        .args([
            "--exact",
            "ts::constraints::callable_values::recursive_object_methods_do_not_abort_analysis",
            "--nocapture",
        ])
        .env(CHILD_SOURCE, source)
        .output()
        .expect("spawn the analysis child");
        assert!(
            child.status.success(),
            "analysis must terminate for {source:?}, got {:?}\n{}{}",
            child.status,
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }
}
/// A callee's parameters shadow the scope its body is walked in. Two walks
/// inherit an outer scope and used to let a parameter fall through to the
/// module symbol it shadows: the argument-independent return summary, which
/// clones the module env, and the speculative class-body walk, which
/// enumerated only plain identifier parameters and so missed every
/// destructured and rest name.
///
/// Each case pairs a module-level definition with a parameter of the same
/// name. Asserting the exact resolved set makes every case a precision
/// control: the shadowed module symbol must not appear, whether or not the
/// argument flow reaches the real one.
#[test]
fn parameters_shadow_module_scope_in_every_binding_form() {
    // (source, call snippet, exact resolved targets, previous result, must stay open)
    let cases: &[(&str, &str, &[&str], &str, bool)] = &[
        // Return summary, simple parameter. `identity` returns its
        // parameter, so its summary must not claim it returns the module's
        // `callback` — that invalid summary used to overwrite the
        // argument-dependent answer at the call site.
        (
            "const callback = function wrong() {};\nfunction identity(callback) { return callback; }\nconst result = identity(function right() {});\nresult();\n",
            "result()",
            &["function right() {}"],
            "function wrong() {}",
            false,
        ),
        // Return summary, destructured parameter.
        (
            "const callback = function wrong() {};\nfunction identity({callback}) { return callback; }\nconst result = identity({callback: function right() {}});\nresult();\n",
            "result()",
            &["function right() {}"],
            "function wrong() {}",
            false,
        ),
        // The rest array supplies its elements as possible targets. The
        // module binding is still shadowed and the position stays open.
        (
            "const callback = function wrong() {};\nfunction identity(...callback) { return callback[0]; }\nconst result = identity(function right() {});\nresult();\n",
            "result()",
            &["function right() {}"],
            "function wrong() {}",
            true,
        ),
        // Constructor and method parameters receive arguments through
        // the row call, including object and array destructuring. Rest
        // bindings remain open without positional element rows.
        (
            "function callback() {}\nclass C {\n  constructor({callback}) { callback(); }\n}\nnew C({callback: function right() {}});\n",
            "callback();",
            &["function right() {}"],
            "function callback() {}",
            false,
        ),
        // Class constructor, array-destructured parameter.
        (
            "function callback() {}\nclass C {\n  constructor([callback]) { callback(); }\n}\nnew C([function right() {}]);\n",
            "callback();",
            &["function right() {}"],
            "function callback() {}",
            false,
        ),
        // Class constructor, rest parameter.
        (
            "function callback() {}\nclass C {\n  constructor(...callback) { callback[0](); }\n}\nnew C(function right() {});\n",
            "callback[0]();",
            &["function right() {}"],
            "function callback() {}",
            true,
        ),
        // A destructured parameter on an ordinary method, not just the
        // constructor.
        (
            "function callback() {}\nclass C {\n  m({callback}) { callback(); }\n}\nnew C().m({callback: function right() {}});\n",
            "callback();",
            &["function right() {}"],
            "function callback() {}",
            false,
        ),
        // Controls: the plain identifier and default-valued forms were
        // already shadowed, and must stay that way.
        (
            "function callback() {}\nclass C {\n  constructor(callback) { callback(); }\n}\nnew C(function right() {});\n",
            "callback();",
            &["function right() {}"],
            "(already unresolved)",
            false,
        ),
        (
            "function callback() {}\nclass C {\n  constructor(callback = function dflt() {}) { callback(); }\n}\nnew C(function right() {});\n",
            "callback();",
            &["function right() {}", "function dflt() {}"],
            "(already unresolved)",
            false,
        ),
    ];
    for &(source, call, expected, previously, must_stay_open) in cases {
        if must_stay_open {
            assert!(complete_targets_at(&[("main.js", source)], call).is_empty());
        }
        assert_eq!(
            resolved_targets_at(&[("main.js", source)], call),
            expected
                .iter()
                .map(|text| (*text).to_string())
                .collect::<BTreeSet<_>>(),
            "{call:?} in {source} (previously reported {previously})"
        );
    }
}
/// The CommonJS interop preambles branch on the module's `__esModule`
/// marker, not on whether it happens to expose a `default` property. Reading
/// one for the other is wrong in both directions, so each case below asserts
/// the exact resolved set: an unmarked module is wrapped even when it exports
/// `default`, and the wrapper nests the whole namespace under `default` even
/// when the module value is not callable.
#[test]
fn commonjs_interop_follows_the_es_module_marker() {
    const HELPERS: &str = "var __importDefault = (this && this.__importDefault) || function (mod) { return (mod && mod.__esModule) ? mod : { \"default\": mod }; };\nvar __importStar = (this && this.__importStar) || function (mod) { if (mod && mod.__esModule) return mod; var r = {}; for (var k in mod) r[k] = mod[k]; r.default = mod; return r; };\n";
    // A transpiled ES module: marked, with both a default and a named export.
    const MARKED: &str = "Object.defineProperty(exports, \"__esModule\", { value: true });\nexports.default = function foo() {};\nexports.m = function m() {};\n";
    // Unmarked CommonJS that happens to export `default`.
    const UNMARKED_DEFAULT: &str = "exports.default = function target() {};\n";
    // Unmarked CommonJS property bag.
    const UNMARKED_BAG: &str = "exports.m = function m() {};\n";
    // Unmarked CommonJS whose module *value* is callable.
    const UNMARKED_FN: &str = "function target() {}\nmodule.exports = target;\n";

    // (lib.js, main.js tail after the preamble, call snippet, exact targets, note)
    let cases: &[(&str, &str, &str, &[&str], &str)] = &[
        // Unmarked, so the helper wraps: `lib.default` is the namespace
        // object, and calling it throws. Reported `target` before.
        (
            UNMARKED_DEFAULT,
            "const lib = __importDefault(require('./lib.js'));\nlib.default();\n",
            "lib.default()",
            &[],
            "invented a target for a call that throws",
        ),
        // The call that *is* reachable on that module: through the wrapper's
        // `default` and then the module's own.
        (
            UNMARKED_DEFAULT,
            "const lib = __importDefault(require('./lib.js'));\nlib.default.default();\n",
            "lib.default.default()",
            &["function target() {}"],
            "missed the reachable call",
        ),
        // A property bag has no callable module value, but `default` still
        // holds the namespace, so this member call is valid.
        (
            UNMARKED_BAG,
            "const lib = __importDefault(require('./lib.js'));\nlib.default.m();\n",
            "lib.default.m()",
            &["function m() {}"],
            "left the namespace unnested",
        ),
        // The default helper returns `{ default: mod }` and nothing else, so
        // the namespace's own members are not on the wrapper.
        (
            UNMARKED_BAG,
            "const lib = __importDefault(require('./lib.js'));\nlib.m();\n",
            "lib.m()",
            &[],
            "exposed a member the default helper does not copy",
        ),
        // The star helper does copy them — the one place the two helpers
        // disagree.
        (
            UNMARKED_BAG,
            "const lib = __importStar(require('./lib.js'));\nlib.m();\n",
            "lib.m()",
            &["function m() {}"],
            "unchanged",
        ),
        (
            UNMARKED_BAG,
            "const lib = __importStar(require('./lib.js'));\nlib.default.m();\n",
            "lib.default.m()",
            &["function m() {}"],
            "left the namespace unnested",
        ),
        // Marked: both helpers return the namespace unchanged.
        (
            MARKED,
            "const lib = __importDefault(require('./lib.js'));\nlib.default();\n",
            "lib.default()",
            &["function foo() {}"],
            "unchanged",
        ),
        (
            MARKED,
            "const lib = __importDefault(require('./lib.js'));\nlib.m();\n",
            "lib.m()",
            &["function m() {}"],
            "unchanged",
        ),
        // Unmarked with a callable module value: `default` reaches it.
        (
            UNMARKED_FN,
            "const lib = __importDefault(require('./lib.js'));\nlib.default();\n",
            "lib.default()",
            &["function target() {}"],
            "unchanged",
        ),
        // Babel's older output requires into a variable first, then wraps
        // that variable. The marker lives on the module, not on the
        // expression handed to the helper, so this shape has to land on the
        // same branch as the inline `require(...)` form.
        (
            MARKED,
            "const mod = require('./lib.js');\nconst lib = __importDefault(mod);\nlib.default();\n",
            "lib.default()",
            &["function foo() {}"],
            "read the marker off the variable's module",
        ),
        (
            UNMARKED_BAG,
            "const mod = require('./lib.js');\nconst lib = __importDefault(mod);\nlib.default.m();\n",
            "lib.default.m()",
            &["function m() {}"],
            "same wrapping decision through a variable",
        ),
        // ...and the impossible call stays impossible through a variable too.
        (
            UNMARKED_DEFAULT,
            "const mod = require('./lib.js');\nconst lib = __importDefault(mod);\nlib.default();\n",
            "lib.default()",
            &[],
            "the wrapped namespace is still not callable",
        ),
        // A parameter shadowing the module name must not inherit its
        // identity: the helper then has no module to read a marker from.
        (
            MARKED,
            "const mod = require('./lib.js');\nfunction use(mod) { return __importDefault(mod); }\nconst lib = use(0);\nlib.default();\n",
            "lib.default()",
            &[],
            "a shadowed module name carries no marker",
        ),
    ];
    for (lib, tail, call, expected, note) in cases {
        let main = format!("{HELPERS}{tail}");
        assert_eq!(
            // Flow-insensitive rows retain both helper branches. A call
            // that throws may therefore carry a candidate, but must never
            // claim it as a complete answer.
            if expected.is_empty() {
                complete_targets_at(&[("main.js", &main), ("lib.js", lib)], call)
            } else {
                resolved_targets_at(&[("main.js", &main), ("lib.js", lib)], call)
            },
            expected
                .iter()
                .map(|text| (*text).to_string())
                .collect::<BTreeSet<_>>(),
            "{call:?} against {lib:?} ({note})"
        );
    }
}
/// `reduce`/`reduceRight` produce exactly one of three values, and which one
/// is decided by the array's length and whether an initial value was passed.
/// Unioning all three invents targets the program cannot produce: the reducer
/// does not run at all on an empty array, nor on a single-element array with
/// no initial value, and the elements are not the result once it does run.
///
/// Each case asserts the exact resolved set, so an invented target fails the
/// same way a lost one does. The reducers all return a callable — a reducer
/// returning a non-callable cannot catch this at all, since it contributes
/// nothing either way.
#[test]
fn reduce_results_follow_array_cardinality() {
    // (source, call snippet, exact targets, why)
    let cases: &[(&str, &str, &[&str], &str)] = &[
        // Empty and no initial value: `reduce` throws before the reducer runs.
        (
            "[].reduce(() => () => 2)();\n",
            "[].reduce(() => () => 2)()",
            &[],
            "an empty reduce throws; nothing is produced",
        ),
        (
            "[].reduceRight(() => () => 2)();\n",
            "[].reduceRight(() => () => 2)()",
            &[],
            "reduceRight throws on the same input",
        ),
        // One element and no initial value: that element is returned and the
        // reducer never runs.
        (
            "[() => 1].reduce(() => () => 2)();\n",
            "[() => 1].reduce(() => () => 2)()",
            &["() => 1"],
            "the lone element is the result; the reducer never runs",
        ),
        (
            "[() => 1].reduceRight(() => () => 2)();\n",
            "[() => 1].reduceRight(() => () => 2)()",
            &["() => 1"],
            "same, from the right",
        ),
        // Two elements: the reducer runs and its return is the result, so the
        // elements are not.
        (
            "[() => 1, () => 3].reduce(() => () => 2)();\n",
            "[() => 1, () => 3].reduce(() => () => 2)()",
            &["() => 2"],
            "the reducer runs, so its return is the only result",
        ),
        // Empty with an initial value: that value is returned untouched.
        (
            "[].reduce(() => () => 2, () => 4)();\n",
            "[].reduce(() => () => 2, () => 4)()",
            &["() => 4"],
            "the initial value passes through",
        ),
        // One element with an initial value: the reducer runs once.
        (
            "[() => 1].reduce(() => () => 2, () => 4)();\n",
            "[() => 1].reduce(() => () => 2, () => 4)()",
            &["() => 2"],
            "an initial value makes the reducer run at length 1",
        ),
        // Length not statically known: every branch stays possible, so the
        // conservative union is kept.
        (
            "function pick(a) { return a; }\nconst arr = pick([() => 1]);\narr.reduce(() => () => 2)();\n",
            "arr.reduce(() => () => 2)()",
            &["() => 1", "() => 2"],
            "an unknown length keeps the union",
        ),
        (
            "const rest = [() => 5];\n[...rest].reduce(() => () => 2)();\n",
            "[...rest].reduce(() => () => 2)()",
            &["() => 2", "() => 5"],
            "a spread contributes an unknown element count",
        ),
        // A receiver that defines its own `reduce` is not an array. This
        // branch runs before ordinary method handling, so without the guard
        // it swallowed the call and answered with the array model.
        (
            "const o = { reduce(f) { return f; } };\no.reduce(() => 1)();\n",
            "o.reduce(() => 1)()",
            &["() => 1"],
            "a custom reduce returns its argument",
        ),
        (
            "const o = { reduce(f) { return () => 7; } };\no.reduce(() => () => 2)();\n",
            "o.reduce(() => () => 2)()",
            &["() => 7"],
            "a custom reduce's own return, not the reducer's",
        ),
    ];
    for (source, call, expected, why) in cases {
        assert_eq!(
            resolved_targets_at(&[("main.js", source)], call),
            expected
                .iter()
                .map(|text| (*text).to_string())
                .collect::<BTreeSet<_>>(),
            "{call:?}: {why}"
        );
    }
}

/// A returned or reassigned callable is answered with every source that can
/// produce it, or with nothing when one of those sources is not followed: an
/// empty answer leaves the call unresolved, while a partial one would report
/// a call as complete that reaches further targets at run time.
#[test]
fn returned_callables_are_complete_or_left_unresolved() {
    const HEADER: &str = "function a() {}\nfunction b() {}\nfunction c() {}\n";
    // (source after the shared declarations, call snippet, exact targets, why)
    let cases: &[(&str, &str, &[&str], &str)] = &[
        (
            "function pick(k, fn) {\n  if (k === 1) return a;\n  if (k === 2) return b;\n  return fn;\n}\nconst f = pick(3, c);\nf();\n",
            "f();",
            &["function a() {}", "function b() {}", "function c() {}"],
            "every branch return is part of the answer, not the first that resolves",
        ),
        (
            "function resolve(k, fn) {\n  if (k) return a;\n  return fn;\n}\nfunction apply(k, fn) {\n  fn = resolve(k, fn);\n  return fn();\n}\napply(1, b);\n",
            "fn();",
            &["function a() {}", "function b() {}"],
            "a reassigned parameter joins the value it is replaced with",
        ),
        (
            "function apply(fn) {\n  fn = wrap(fn);\n  return fn();\n}\napply(a);\n",
            "fn();",
            &[],
            "a reassignment from an unknown call drops the stale parameter binding",
        ),
        (
            "function apply(fn) {\n  fn = fn || b;\n  return fn();\n}\napply(a);\n",
            "fn();",
            &["function a() {}", "function b() {}"],
            "an `||` joins both operands: the value flow does not follow truthiness, so the default joins the bound function",
        ),
        (
            "function pick(k, fn) {\n  if (k) return a;\n  return lookup(fn);\n}\nconst f = pick(1, b);\nf();\n",
            "f();",
            &[],
            "a return this walk cannot follow leaves the call unresolved",
        ),
        (
            "function pick(k, fn) {\n  switch (k) {\n    case 1:\n      return fn;\n  }\n  return a;\n}\nconst f = pick(1, b);\nf();\n",
            "f();",
            &["function a() {}", "function b() {}"],
            "a return inside a switch joins the later return",
        ),
        (
            "function pick(k, fn) {\n  if (k) return a;\n  return lookup(fn);\n}\nfunction main() {\n  const f = pick(1, b);\n  f();\n}\nmain();\n",
            "f();",
            &[],
            "an unknown return also blocks the returned value bound inside a function",
        ),
        (
            "function pick(k, fn) {\n  switch (k) {\n    case 1:\n      return fn;\n  }\n  return a;\n}\nfunction main() {\n  const f = pick(1, b);\n  f();\n}\nmain();\n",
            "f();",
            &["function a() {}", "function b() {}"],
            "a returned parameter joins the other returns of the function, inside a caller too",
        ),
        (
            "function make() {\n  let g = a;\n  g = wrap(g);\n  return g;\n}\nfunction main() {\n  const f = make();\n  f();\n}\nmain();\n",
            "f();",
            &[],
            "a reassigned local alias no longer names its first value",
        ),
        (
            "function pick(k) {\n  if (k) return a;\n  return null;\n}\nconst f = pick(1);\nf();\n",
            "f();",
            &["function a() {}"],
            "a returned primitive cannot be called, so it does not block the answer",
        ),
        (
            "function apply(fn) {\n  var fn = lookup();\n  return fn();\n}\napply(a);\n",
            "fn();",
            &[],
            "a `var` redeclaring a parameter replaces its value",
        ),
        (
            "function apply(fn) {\n  return fn();\n  function fn() {}\n}\napply(a);\n",
            "fn();",
            &["function a() {}", "function fn() {}"],
            "a function declaration named like a parameter shares its binding; the value flow does not order the hoisted declaration after the argument, so the argument joins it",
        ),
        (
            "function apply(fn) {\n  if (flag) {\n    function fn() {}\n  }\n  return fn();\n}\napply(a);\n",
            "fn();",
            &["function a() {}"],
            "a function declaration in a block named like a parameter binds the block's name, not the parameter",
        ),
        (
            "function apply(fn, fns) {\n  for (var fn of fns) {}\n  return fn();\n}\napply(a, [lookup()]);\n",
            "fn();",
            &[],
            "a `var` in a `for…of` head writes the parameter it redeclares",
        ),
        (
            "function apply(fn) {\n  if (flag) {\n    var fn = b;\n  }\n  return fn();\n}\napply(a);\n",
            "fn();",
            &["function a() {}", "function b() {}"],
            "a `var` redeclaration that may not run joins the parameter's value",
        ),
        (
            "function pick(k) {\n  if (k) return a;\n  return lookup();\n}\npick(1)();\n",
            "pick(1)();",
            &[],
            "a call through a call result with an unfollowed return stays unresolved",
        ),
        (
            "var o = {\n  get f() {\n    if (flag) return a;\n    return lookup();\n  },\n};\no.f();\n",
            "o.f();",
            &[],
            "a getter with an unfollowed return leaves its call unresolved",
        ),
        (
            "var o = {\n  get f() {\n    if (flag) return a;\n    return lookup();\n  },\n};\no[\"f\"]();\n",
            "o[\"f\"]();",
            &[],
            "a computed getter call with an unfollowed return stays unresolved",
        ),
        (
            "function f1() {\n  if (flag) return b;\n  return f2();\n}\nfunction f2() {\n  return f3();\n}\nfunction f3() {\n  return f4();\n}\nfunction f4() {\n  return f5();\n}\nfunction f5() {\n  return f6();\n}\nfunction f6() {\n  return f7();\n}\nfunction f7() {\n  return f8();\n}\nfunction f8() {\n  return f9();\n}\nfunction f9() {\n  return f10();\n}\nfunction f10() {\n  return f11();\n}\nfunction f11() {\n  return f12();\n}\nfunction f12() {\n  return f13();\n}\nfunction f13() {\n  return f14();\n}\nfunction f14() {\n  return f15();\n}\nfunction f15() {\n  return f16();\n}\nfunction f16() {\n  return f17();\n}\nfunction f17() {\n  return f18();\n}\nfunction f18() {\n  return f19();\n}\nfunction f19() {\n  return f20();\n}\nfunction f20() {\n  return a;\n}\nf1()();\n",
            "f1()();",
            &["function a() {}", "function b() {}"],
            "the value flow follows a return chain of any depth",
        ),
        (
            "function main() {\n  var o = {\n    m() {\n      return lookup();\n    },\n  };\n  var f = a;\n  {\n    let f = o.m();\n    f();\n  }\n}\nmain();\n",
            "f();",
            &[],
            "a method whose only return is unfollowed does not keep a shadowed binding",
        ),
    ];
    // TypeScript assignment targets may wrap the written name.
    let ts_cases: &[(&str, &str, &[&str], &str)] = &[
        (
            "function make() {\n  let g = a;\n  (g as any) = wrap(g);\n  return g;\n}\nfunction main() {\n  const f = make();\n  f();\n}\nmain();\n",
            "f();",
            &[],
            "a write through a type assertion still replaces the local alias",
        ),
        (
            "function make() {\n  let g = a;\n  g! = wrap(g);\n  return g;\n}\nfunction main() {\n  const f = make();\n  f();\n}\nmain();\n",
            "f();",
            &[],
            "a write through a non-null assertion still replaces the local alias",
        ),
        (
            "function make() {\n  let g = a;\n  (g) = wrap(g);\n  return g;\n}\nfunction main() {\n  const f = make();\n  f();\n}\nmain();\n",
            "f();",
            &[],
            "a parenthesized write still replaces the local alias",
        ),
    ];
    let all_cases = cases
        .iter()
        .map(|case| ("main.js", case))
        .chain(ts_cases.iter().map(|case| ("main.ts", case)));
    for (path, (body, call, expected, why)) in all_cases {
        let source = format!("{HEADER}{body}");
        assert_eq!(
            // A site the solve marks open keeps its known candidates as
            // conservative edges; only a complete answer counts here.
            if expected.is_empty() {
                complete_targets_at(&[(path, &source)], call)
            } else {
                resolved_targets_at(&[(path, &source)], call)
            },
            expected
                .iter()
                .map(|text| (*text).to_string())
                .collect::<BTreeSet<_>>(),
            "{call:?}: {why}"
        );
    }
}

/// Recursive calls add rows for their syntax, without expanding call trees.
fn recursive_rows(self_calls: usize) -> usize {
    let calls = (0..self_calls)
        .map(|index| format!("  walk(node.child{index});\n"))
        .collect::<String>();
    let source = format!("function walk(node) {{\n{calls}  return node;\n}}\nwalk({{}});\n");
    let file = crate::analysis_api::SourceFile::new(
        crate::internal_core::FileId::from_raw(0),
        std::path::PathBuf::from("main.js"),
        "main.js".to_string(),
        crate::internal_core::Language::TypeScript,
        source.into(),
        "test-hash".to_string(),
    );
    let flows = super::lower_ts_source_value_flows(&file);
    assert!(flows.lowered);
    assert_eq!(flows.calls.len(), self_calls + 1);
    flows.rows.len()
}

#[test]
fn recursive_member_calls_add_rows_linearly() {
    let single = recursive_rows(1);
    let double = recursive_rows(2);
    assert!(double > single);
    assert_eq!(recursive_rows(3) - double, double - single);
}

#[test]
fn many_recursive_member_calls_keep_the_row_count_linear() {
    let single = recursive_rows(1);
    let extra = recursive_rows(2) - single;
    for count in [17, 32] {
        assert_eq!(recursive_rows(count), single + (count - 1) * extra);
    }
}

/// The links followed from binds in a program where `classes` classes each
/// register handlers bound in the constructor on one shared emitter.
fn links_followed_from_binds(classes: usize) -> usize {
    use super::described::bound_paths::LINKS_FOLLOWED;
    let classes = (0..classes)
        .map(|index| {
            format!(
                "export class C{index} {{\n\
                 \x20 constructor() {{\n\
                 \x20   this.open = this.open.bind(this);\n\
                 \x20   this.close = this.close.bind(this);\n\
                 \x20   bus.on('open', this.open);\n\
                 \x20   bus.on('close', this.close);\n\
                 \x20 }}\n\
                 \x20 open() {{ this.close(); }}\n\
                 \x20 close() {{ bus.emit('close'); }}\n\
                 }}\nnew C{index}();\n"
            )
        })
        .collect::<String>();
    let source = format!(
        "class Bus {{\n\
         \x20 constructor() {{ this.handlers = {{}}; }}\n\
         \x20 on(name, handler) {{ (this.handlers[name] ||= []).push(handler); }}\n\
         \x20 emit(name) {{ for (const handler of this.handlers[name]) handler(); }}\n\
         }}\n\
         const bus = new Bus();\n{classes}"
    );
    let file = crate::analysis_api::SourceFile::new(
        crate::internal_core::FileId::from_raw(0),
        std::path::PathBuf::from("main.js"),
        "main.js".to_string(),
        crate::internal_core::Language::TypeScript,
        source.into(),
        "test-hash".to_string(),
    );
    let flows = super::lower_ts_source_value_flows(&file);
    assert!(flows.lowered);
    LINKS_FOLLOWED.set(0);
    super::described::describe(&flows, |_| true);
    LINKS_FOLLOWED.get()
}

/// Following each function through each bind would multiply the functions by
/// the binds.
#[test]
fn many_bound_handlers_on_one_emitter_follow_each_bind_once() {
    let single = links_followed_from_binds(25);
    let double = links_followed_from_binds(50);
    assert!(single > 0);
    assert!(double < 3 * single, "{single} links grew to {double}");
}

/// An exported function can run on the module's namespace, but a class
/// constructor only ever runs on a new object.
#[test]
fn only_callable_exports_run_on_the_module_namespace() {
    const REST: &str = "function inner() {}\nexport function other() { this.go(); }\n";
    let class = format!("{REST}export class A {{ constructor() {{ this.go = inner; }} }}\n");
    let function = format!("{REST}export function A() {{ this.go = inner; }}\n");
    assert!(resolved_targets_at(&[("main.js", &class)], "this.go()").is_empty());
    assert_eq!(
        resolved_targets_at(&[("main.js", &function)], "this.go()"),
        BTreeSet::from(["function inner() {}".to_string()])
    );
}

/// `arguments` passed on once keeps each value at its position. Passed on
/// again, it holds what an `apply` of its own wrote to it before.
#[test]
fn forwarded_arguments_keep_their_positions() {
    let source = |body: &str| {
        format!(
            "function a() {{}}\nfunction b() {{}}\nfunction late() {{}}\n\
             function target(first, second) {{ first(); }}\n\
             const own = {{ apply(self, list) {{ list[0] = late; }} }};\n\
             function forward() {{ {body} }}\nforward(a, b);\n"
        )
    };
    let targets = |body: &str| resolved_targets_at(&[("main.js", &source(body))], "first()");
    let name = |name: &str| format!("function {name}() {{}}");
    assert_eq!(
        targets("target.apply(this, arguments);"),
        BTreeSet::from([name("a")])
    );
    assert!(
        targets("own.apply(this, arguments); target.apply(this, arguments);")
            .contains(&name("late"))
    );
    assert!(
        targets("for (const f of [own, target]) f.apply(this, arguments);").contains(&name("late"))
    );
}

/// Repeated calls, heap updates and deep call chains reach the same shared
/// binding places without re-entering the frontend's function bodies.
#[test]
fn repeated_calls_and_heap_updates_keep_their_callable_targets() {
    const PRELUDE: &str = "function a() {}\nfunction b() {}\n";
    let cases: &[(&str, &str, bool)] = &[
        (
            "a callee called three times with nothing changed between the calls",
            "function leaf(f) { f(); }\n\
             function use(f) { leaf(f); }\n\
             function main(f) { use(f); use(f); use(f); }\n\
             main(a);\n",
            true,
        ),
        (
            "a prototype method assigned between the second and third call",
            "function Foo() {}\n\
             function use() { const o = new Foo(); o.m(); }\n\
             function main() { use(); use(); Foo.prototype.m = a; use(); }\n\
             main();\n",
            false,
        ),
        (
            "prototype methods assigned during the recorded walk",
            "function Foo() {}\n\
             function use() {\n\
             \x20 const o = new Foo();\n\
             \x20 o.n4();\n\
             \x20 Foo.prototype.n4 = o.n3;\n\
             \x20 Foo.prototype.n3 = o.n2;\n\
             \x20 Foo.prototype.n2 = o.n1;\n\
             \x20 Foo.prototype.n1 = o.m;\n\
             \x20 Foo.prototype.m = a;\n\
             }\n\
             function main() { use(); use(); use(); use(); use(); use(); use(); }\n\
             main();\n",
            false,
        ),
        (
            "a class declared between the second and third call",
            "function use() { const o = new Foo(); o.m(); }\n\
             function main() { use(); use(); const Foo = class { m() {} }; use(); }\n\
             main();\n",
            false,
        ),
        (
            "a class with static members declared between the second and third call",
            "function use() { Foo.z = b; Foo.m(); }\n\
             function main() { use(); use(); const Foo = class { static m() {} }; use(); }\n\
             main();\n",
            false,
        ),
        (
            "a static member assigned between the second and third call",
            "class Foo {}\n\
             function use() { Foo.z = b; Foo.m(); }\n\
             function main() { use(); use(); Foo.m = a; use(); }\n\
             main();\n",
            false,
        ),
        (
            "the same callee at another invocation depth",
            &format!(
                "function leaf(f) {{ f(); }}\n\
                 function use() {{ leaf(a); }}\n\
                 {}function d15() {{ use(); }}\n\
                 function main() {{ d1(); d1(); use(); }}\n\
                 main();\n",
                (1..15)
                    .map(|depth| format!("function d{depth}() {{ d{}(); }}\n", depth + 1))
                    .collect::<String>()
            ),
            false,
        ),
        (
            "the same callee under another walk guard",
            "function use(x, k) { x.f(k); }\n\
             function main(bb) {\n\
             \x20 const o = { f(cb) { cb(); use(this, bb); use(this, bb); } };\n\
             \x20 o.f(a);\n\
             \x20 use(o, bb);\n\
             }\n\
             main(b);\n",
            false,
        ),
        (
            "the same callee under another super",
            "function main(pp) {\n\
             \x20 const t = { h() { super.m1(); } };\n\
             \x20 const r = { m3() { q.g(); (t || t).h(); } };\n\
             \x20 const r2 = { m3: r.m3 };\n\
             \x20 const q = { g() { r.m3(); (t || t).h(); (t || t).h(); } };\n\
             \x20 Object.setPrototypeOf(r, pp);\n\
             \x20 r2.m3();\n\
             \x20 q.g();\n\
             }\n\
             const p = { m1() {} };\n\
             main(p);\n",
            false,
        ),
        (
            "a callee that spends the walk budget, then a walk that needs it",
            &format!(
                "function use(x) {{ x.g1(x); }}\n\
                 function main(cb) {{\n\
                 \x20 const o = {{\n\
                 {}\x20   g13() {{}},\n\
                 \x20   mk() {{ return {{ run(j) {{ j(); }} }}; }},\n\
                 \x20   f(k) {{ use(o); o.mk().run(k); }},\n\
                 \x20 }};\n\
                 \x20 o.f(cb);\n\
                 \x20 o.f(cb);\n\
                 \x20 o.f(cb);\n\
                 }}\n\
                 main(a);\n",
                (1..13)
                    .map(|level| format!(
                        "    g{level}(y) {{ y.g{next}(y); y.g{next}(y); }},\n",
                        next = level + 1
                    ))
                    .collect::<String>()
            ),
            true,
        ),
    ];
    let expectations: &[(&str, &[&str])] = &[
        ("f()", &["function a() {}"]),
        ("o.m()", &["function a() {}"]),
        ("o.n4()", &["function a() {}"]),
        ("o.m()", &[]),
        ("Foo.m()", &[]),
        ("Foo.m()", &["function a() {}"]),
        ("f()", &["function a() {}"]),
        ("cb()", &["function a() {}", "function b() {}"]),
        ("r2.m3()", &["m3() { q.g(); (t || t).h(); }"]),
        ("j()", &["function a() {}"]),
    ];
    assert_eq!(cases.len(), expectations.len());
    for ((case, body, _), (call, expected)) in cases.iter().zip(expectations) {
        let source = format!("{PRELUDE}{body}");
        assert_eq!(
            if expected.is_empty() {
                complete_targets_at(&[("main.js", &source)], call)
            } else {
                resolved_targets_at(&[("main.js", &source)], call)
            },
            expected
                .iter()
                .map(|text| (*text).to_string())
                .collect::<BTreeSet<_>>(),
            "{case}"
        );
    }
}

#[test]
fn an_unknown_computed_read_keeps_reachable_callback_parameters_open() {
    let source = "function a() {} function b() {} function invoke(fn) { fn(); } const table = {run: invoke}; table[unknownKey](b); invoke(a);";
    let files = [("main.js", source)];
    assert!(resolved_targets_at(&files, "fn()").contains("function a() {}"));
    assert!(complete_targets_at(&files, "fn()").is_empty());
}

#[test]
fn private_members_are_lexically_scoped_to_declaring_class() {
    // Subclass private members never override base class private members.
    let derived = r#"
class A { #p(){return 1} #f=()=>1; run(){this.#p();this.#f()} }
class B extends A { #p(){return 2} #f=()=>2 }
new B().run();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", derived)], "this.#p()"),
        BTreeSet::from(["#p(){return 1}".to_string()])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", derived)], "this.#f()"),
        BTreeSet::from(["()=>1".to_string()])
    );

    // Mixed dispatch of two unrelated classes must not mix private members.
    let mixed = r#"
class A { #p(){return 1} #f=()=>1; run(){this.#p();this.#f()} }
class B { #p(){return 2} #f=()=>2; run(){} }
export function use(k){const x=k?new A():new B();x.run()}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", mixed)], "this.#p()"),
        BTreeSet::from(["#p(){return 1}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", mixed)], "this.#f()"),
        BTreeSet::from(["()=>1".to_string()])
    );

    // Equal class spans in different files must stay lexically separate.
    let file_a = "export class C { #p(){return 1} #f=()=>1; run(){this.#p();this.#f()} }\n";
    let file_b = "export class C { #p(){return 2} #f=()=>2; run(){} }\n";
    let main_cross = r#"
import { C as A } from "./a.js";
import { C as B } from "./b.js";
export function use(k) { const x = k ? new A() : new B(); x.run(); }
"#;
    let files = [("a.js", file_a), ("b.js", file_b), ("main.js", main_cross)];
    let repo = tempfile::tempdir().unwrap();
    for (name, body) in files {
        std::fs::write(repo.path().join(name), body).unwrap();
    }
    let output =
        crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path()).unwrap();
    let file_a_id = output
        .db
        .files()
        .iter()
        .find(|f| f.relative_path == "a.js")
        .unwrap()
        .id;
    let functions: BTreeMap<_, _> = output.db.functions().iter().map(|f| (f.id, f)).collect();
    let paths: BTreeMap<_, _> = output
        .db
        .files()
        .iter()
        .map(|f| (f.id, f.relative_path.as_str()))
        .collect();
    let sources: BTreeMap<_, _> = files.into_iter().collect();
    for (needle, expected) in [("this.#p()", "#p(){return 1}"), ("this.#f()", "()=>1")] {
        let start = file_a.find(needle).unwrap() as u32;
        let site = output
            .db
            .call_sites()
            .iter()
            .find(|s| s.file == file_a_id && s.span.start_byte == start)
            .unwrap();
        let got: BTreeSet<(String, String)> = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|e| e.site == site.id && e.status == CallTargetStatus::Resolved)
            .filter_map(|e| {
                let target = functions.get(&e.target_function?)?;
                let path = paths[&target.file];
                let body = sources[path];
                Some((
                    path.to_string(),
                    body[target.span.start_byte as usize..target.span.end_byte as usize]
                        .to_string(),
                ))
            })
            .collect();
        assert_eq!(
            got,
            BTreeSet::from([("a.js".to_string(), expected.to_string())]),
            "cross-file equal span private {needle}"
        );
    }

    // Nested classes: outer private name visible, shadowed private name stays local.
    let nested = r#"
class Outer {
    #outer() { return 1; }
    #same() { return 2; }
    make() {
        const self = this;
        class Inner {
            #same() { return 3; }
            go() { self.#outer(); this.#same(); }
        }
        new Inner().go();
    }
}
new Outer().make();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", nested)], "self.#outer()"),
        BTreeSet::from(["#outer() { return 1; }".to_string()])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", nested)], "this.#same()"),
        BTreeSet::from(["#same() { return 3; }".to_string()])
    );

    let nested_shadow_mismatch = r#"
class Outer {
    #same() { return 2; }
    make() {
        const self = this;
        return class Inner {
            #same() { return 3; }
            go() { self.#same(); }
        };
    }
}
const Inner = new Outer().make();
new Inner().go();
"#;
    assert!(
        resolved_targets_at(&[("main.js", nested_shadow_mismatch)], "self.#same()").is_empty(),
        "inner #same must not resolve to outer #same"
    );

    // Forward references, private field writes, optional calls, and private getters.
    let forward_and_writes = r#"
class C {
    run() {
        this.#later();
        this.#opt?.();
        const arrow = () => this.#w();
        arrow();
    }
    setWriter() { this.#w = () => 3; }
    #later() { return 1; }
    #opt = () => 2;
    #w = () => 0;
}
const c = new C();
c.setWriter();
c.run();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", forward_and_writes)], "this.#later()"),
        BTreeSet::from(["#later() { return 1; }".to_string()])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", forward_and_writes)], "this.#opt?.()"),
        BTreeSet::from(["() => 2".to_string()])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", forward_and_writes)], "this.#w()"),
        BTreeSet::from(["() => 0".to_string(), "() => 3".to_string()])
    );

    let private_getter = r#"
class C {
    run() { this.#g(); }
    get #g() { return () => 4; }
}
new C().run();
"#;
    assert!(resolved_targets_at(&[("main.js", private_getter)], "this.#g()").contains("() => 4"));

    // Unbranded borrow must never resolve to another class's private member.
    let unbranded = r#"
class A { #p(){return 1} run(){this.#p()} }
class B { #p(){return 2} }
const a = new A();
a.run.call(new B());
"#;
    assert!(resolved_targets_at(&[("main.js", unbranded)], "this.#p()").is_empty());

    // Control: public method override still reaches the subclass override.
    let public_override = r#"
class A { m(){return 1} run(){this.m()} }
class B extends A { m(){return 2} }
new B().run();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", public_override)], "this.m()"),
        BTreeSet::from(["m(){return 2}".to_string()])
    );

    // Computed string access must not expose private fields.
    let private_hidden = r##"
class A {
    #secret = () => 1;
    pub = () => 2;
    run(k) { this[k](); }
}
new A().run("#secret");
"##;
    assert!(!resolved_targets_at(&[("main.js", private_hidden)], "this[k]()").contains("() => 1"));
}

#[test]
fn member_dispatch_pairs_receivers_with_their_methods() {
    // Mixed dispatch of two unrelated classes must pair each receiver with its own run().
    let mixed = r#"
class A { m(){return 1} #p(){return 2} #f=()=>3; run(){this.m();this.#p();this.#f()} }
class B { m(){return 4} #p(){return 5} #f=()=>6; run(){return 7} }
export function use(k){const x=k?new A():new B();x.run()}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", mixed)], "x.run()"),
        BTreeSet::from([
            "run(){this.m();this.#p();this.#f()}".to_string(),
            "run(){return 7}".to_string(),
        ])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", mixed)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", mixed)], "this.#p()"),
        BTreeSet::from(["#p(){return 2}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", mixed)], "this.#f()"),
        BTreeSet::from(["()=>3".to_string()])
    );

    // Inherited base dispatch to sibling overrides (exported outside instances).
    let inherit_exported = r#"
class Base{run(){this.act()}}
export class A extends Base{act(){this.m()} m(){return 1}}
export class B extends Base{act(){return 0} m(){return 2}}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", inherit_exported)], "this.act()"),
        BTreeSet::from(["act(){this.m()}".to_string(), "act(){return 0}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", inherit_exported)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string()])
    );
    // Exported classes remain open to outside subclasses.
    assert!(complete_targets_at(&[("main.js", inherit_exported)], "this.m()").is_empty());

    // Same inheritance pattern without exports.
    let inherit_local = r#"
class Base{run(){this.act()}}
class A extends Base{act(){this.m()} m(){return 1}}
class B extends Base{act(){return 0} m(){return 2}}
new A().run();
new B().run();
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", inherit_local)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string()])
    );

    // Candidate receiver without the called property must not pollute the other class's `this`.
    let missing_prop = r#"
class A { m(){return 1} run(){this.m()} }
class B { m(){return 2} }
export function use(k){const x=k?new A():new B();x.run()}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", missing_prop)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string()])
    );

    // Control: explicit borrow via .call still reaches both methods.
    let borrow_ok = r#"
class A { m(){return 1} run(){this.m()} }
class B { m(){return 2} }
const a=new A();
a.run();
a.run.call(new B());
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", borrow_ok)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string(), "m(){return 2}".to_string()])
    );

    // Arrow inherits lexical `this` from paired method; nested function binds its own.
    let arrow_and_nested = r#"
class A {
    m(){return 1}
    n(){return 10}
    run(){
        const arrow = () => this.m();
        arrow();
        function inner(){ this.n(); }
        inner();
    }
}
class B { m(){return 2} n(){return 20} run(){} }
export function use(k){const x=k?new A():new B();x.run()}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", arrow_and_nested)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string()])
    );
    assert!(resolved_targets_at(&[("main.js", arrow_and_nested)], "this.n()").is_empty());

    // Static vs instance separation when receiver can be constructor or instance.
    let static_vs_instance = r#"
class A {
    static m(v){return 1}
    m(v){return 2}
    static run(){return this.m(1)}
    run(){return this.m(2)}
}
export function use(k){const x=k?A:new A();x.run()}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", static_vs_instance)], "this.m(1)"),
        BTreeSet::from(["m(v){return 1}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", static_vs_instance)], "this.m(2)"),
        BTreeSet::from(["m(v){return 2}".to_string()])
    );

    // Explicit method assignment keeps both receivers paired with the reassigned method.
    let reassigned = r#"
class A { m(){return 1} run(){this.m()} }
class B { m(){return 2} }
const a = new A();
const b = new B();
b.run = a.run;
export function use(k){const x=k?a:b;x.run()}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", reassigned)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string(), "m(){return 2}".to_string()])
    );

    // Overridden public method on subclass reached through inherited base method.
    let public_override = r#"
class Base { m(){return 1} run(){this.m()} }
class Sub extends Base { m(){return 2} }
export function use(k){const x=k?new Base():new Sub();x.run()}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", public_override)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string(), "m(){return 2}".to_string()])
    );

    // `super.run()` keeps the subclass instance as `this`.
    let super_call = r#"
class Base { m(){return 1} run(){this.m()} }
class Sub extends Base { m(){return 2} run(){super.run()} }
new Sub().run();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", super_call)], "this.m()"),
        BTreeSet::from(["m(){return 2}".to_string()])
    );
}

#[test]
fn ordered_mutable_locals_snapshot_values_at_proven_reads() {
    // Capture before reassignment must not include the later wrapper (self-edge).
    let capture = r#"
export function make(flag){ let f=()=>1; if(flag){const old=f; f=()=>old()} return f }
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", capture)], "old()"),
        BTreeSet::from(["()=>1".to_string()])
    );

    // Sequential reassignment: snapshot sees earlier value, later read sees reassigned value.
    let seq_let = r#"
function a(){return 1} function b(){return 2}
let f = a;
const g = f;
f = b;
g();
f();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", seq_let)], "g()"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", seq_let)], "f()"),
        BTreeSet::from(["function b(){return 2}".to_string()])
    );

    // A function that writes the local, also one called at once, runs apart
    // from the code around it.
    let varfirst = r#"
function a(){return 1} function b(){return 2}
var f = a;
(function(){ if (!f()) f = b; })();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", varfirst)], "f()"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
        ])
    );

    // Two sequential optional wrappers: first sees base only, second sees base + first wrapper.
    let two_wrappers = r#"
export function build(c1, c2) {
    let f = () => 1;
    if (c1) { const prev1 = f; f = () => prev1(); }
    if (c2) { const prev2 = f; f = () => prev2(); }
    return f;
}
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", two_wrappers)], "prev1()"),
        BTreeSet::from(["() => 1".to_string()])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", two_wrappers)], "prev2()"),
        BTreeSet::from(["() => 1".to_string(), "() => prev1()".to_string()])
    );

    // Earlier conditional assignment really can reach the copy.
    let cond_before = r#"
function a(){return 1} function b(){return 2} function c(){return 3}
export function run(flag) {
    let f = a;
    if (flag) { f = b; }
    const g = f;
    f = c;
    g();
    f();
}
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", cond_before)], "g()"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
        ])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", cond_before)], "f()"),
        BTreeSet::from(["function c(){return 3}".to_string()])
    );

    // Direct delayed closure read must see all assignments, not lexical-time snapshot.
    let delayed_closure = r#"
function a(){return 1} function b(){return 2}
let f = a;
const read = () => f();
f = b;
read();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", delayed_closure)], "f()"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
        ])
    );

    // Deferred writer in a closure disqualifies snapshot narrowing.
    let deferred_writer = r#"
function a(){return 1} function b(){return 2}
let f = a;
function mutate() { f = b; }
mutate();
const g = f;
g();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", deferred_writer)], "g()"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
        ])
    );

    // Loop back-edge writer disqualifies snapshot narrowing.
    let loop_writer = r#"
function a(){return 1} function b(){return 2}
let f = a;
for (let i = 0; i < 2; i++) {
    const g = f;
    g();
    f = b;
}
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", loop_writer)], "g()"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
        ])
    );

    // Shadowed locals keep independent snapshots.
    let shadowed = r#"
function a(){return 1} function b(){return 2} function c(){return 3}
let f = a;
{
    let f = b;
    const g = f;
    f = c;
    g();
}
f();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", shadowed)], "g()"),
        BTreeSet::from(["function b(){return 2}".to_string()])
    );
    assert_eq!(
        complete_targets_at(&[("main.js", shadowed)], "f()"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );

    // Object mutation through an alias is not hidden by value snapshots.
    let object_alias = r#"
function a(){return 1} function b(){return 2}
let o = { fn: a };
const alias = o;
o.fn = b;
alias.fn();
"#;
    assert_eq!(
        complete_targets_at(&[("main.js", object_alias)], "alias.fn()"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
        ])
    );
}

/// Each body runs `f` or `g` at `at`. The targets are what some run of it
/// reaches, and no exact claim may name fewer.
#[test]
fn a_read_sees_only_the_writes_that_can_run_last_before_it() {
    let target = |name: &str| format!("function {name}() {{ return \"{name}\"; }}");
    for (body, at, runs) in [
        // The declaration of a `var` can be skipped.
        ("if (k) { var f = a; } else { f = b; } f();", "f()", "ab"),
        ("if (k) { f = a; } else { var f = b; } f();", "f()", "ab"),
        ("f = b; if (k) { var f = a; } f();", "f()", "ab"),
        ("f = b; switch (k) { case 1: var f = a; } f();", "f()", "ab"),
        ("f = b; try { t(k); var f = a; } catch {} f();", "f()", "ab"),
        ("f = b; l: { if (k) break l; var f = a; } f();", "f()", "ab"),
        ("f = b; while (k--) { var f = a; } f();", "f()", "ab"),
        (
            "if (k) var f = a; else if (t(k)) f = b; else f = c; f();",
            "f()",
            "abc",
        ),
        // Without an initializer it writes nothing.
        ("f = b; var f; f();", "f()", "b"),
        // A write inside an expression statement keeps its place.
        ("let f = a; const g = f; (f = b); g();", "g()", "a"),
        ("let f = a; const g = f; k && (f = b); g();", "g()", "a"),
        ("let f = a; k && (f = b); f();", "f()", "ab"),
        ("let f = a; k ?? (f = b); f();", "f()", "ab"),
        ("let f = c; k ? (f = a) : (f = b); f();", "f()", "ab"),
        ("let f = c; k ? (f = a) : 0; f();", "f()", "ac"),
        // A jump can skip a write, and a loop can repeat one.
        ("let f = a; l: { if (k) break l; f = b; } f();", "f()", "ab"),
        (
            "let f = a; l: { for (const x of k) { if (x) break l; } f = b; } f();",
            "f()",
            "ab",
        ),
        (
            "let f = a; try { t(k); f = b; } catch { f(); }",
            "f()",
            "ab",
        ),
        (
            "for (let i = 0, f = a; i < 2; i++) { f(); f = b; }",
            "f()",
            "ab",
        ),
        ("let f = a; do { f(); f = b; } while (k);", "f()", "ab"),
        ("let f = a; for (const x of k) { f = b; } f();", "f()", "ab"),
        (
            "let f = a; (() => { if (k) return; f = b; })(); f();",
            "f()",
            "ab",
        ),
        (
            "let f = a; (function () { f(); f = b; if (k) arguments.callee(); })();",
            "f()",
            "ab",
        ),
        // After a statement that may write it, the local holds its value from
        // before or one written there, not one written later.
        (
            "let f = a; switch (k) { case 1: f = b; break; } const g = f; f = c; g();",
            "g()",
            "ab",
        ),
        (
            "let f = a; while (k--) { f = b; } const g = f; f = c; g();",
            "g()",
            "ab",
        ),
        (
            "let f = a; try { t(k); f = b; } catch {} const g = f; f = c; g();",
            "g()",
            "ab",
        ),
        (
            "let f = a; l: { if (k) break l; f = b; } const g = f; f = c; g();",
            "g()",
            "ab",
        ),
        (
            "let f = a; try { t(k); f = b; } finally { f = c; } f();",
            "f()",
            "c",
        ),
        // The value before is not known, so every write counts.
        (
            "for (const x of k) { const g = f; g(); switch (x) { case 1: f = b; } f = c; } var f = a;",
            "g()",
            "abc",
        ),
        // The operands of a comma expression run in order.
        ("let f = a; const g = f; f = c, k++; g();", "g()", "a"),
        ("let f = a; k++, f = b, t(k); f();", "f()", "b"),
        // A binding of the loop body starts anew each time.
        (
            "for (const x of k) { let f = a; const g = f; f = b; g(); }",
            "g()",
            "a",
        ),
    ] {
        let functions = ["a", "b", "c"].map(target).join("\n");
        let source = format!(
            "{functions}\nfunction t(x) {{ return x; }}\nexport function run(k) {{ {body} }}\n"
        );
        assert_eq!(
            resolved_targets_at(&[("main.js", &source)], at),
            runs.chars().map(|name| target(&name.to_string())).collect(),
            "{body}"
        );
    }

    // The value keeps all its sources on the way to another function.
    for (use_it, at) in [("return { h: f };", "run(1).h()"), ("return go(f);", "x()")] {
        let source = format!(
            "{}\n{}\nfunction go(x) {{ x(); }}\nfunction run(k) {{ if (k) {{ var f = a; }} else {{ f = b; }} {use_it} }}\nrun(1).h();\n",
            target("a"),
            target("b")
        );
        assert_eq!(
            resolved_targets_at(&[("main.js", &source)], at),
            BTreeSet::from([target("a"), target("b")]),
            "{use_it}"
        );
    }
}

#[test]
fn arguments_object_forwards_positional_and_rest_arguments_through_call_and_apply() {
    // Minimal arguments[0] with .call and .apply and zero declared formals.
    let args_min = r#"
function fn(){return 1}
function use(){const f=arguments[0]; f.call(null); f.apply(null,[])}
use(fn);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", args_min)], "f.call(null)"),
        BTreeSet::from(["function fn(){return 1}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", args_min)], "f.apply(null,[])"),
        BTreeSet::from(["function fn(){return 1}".to_string()])
    );

    // Wrapper forwarding arguments[0] via .call to another function calling .apply.
    let args2 = r#"
function fn(){return 1}
function wrap(f){return function(){return f.call(this,arguments[0])}}
function use(g){g.apply(null,[])}
wrap(use)(fn);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", args2)], "f.call(this,arguments[0])"),
        BTreeSet::from(["function use(g){g.apply(null,[])}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", args2)], "g.apply(null,[])"),
        BTreeSet::from(["function fn(){return 1}".to_string()])
    );

    // Wrapper forwarding whole `arguments` object via .apply.
    let args4 = r#"
function fn(){return 1}
function wrap(f){return function(){return f.apply(this,arguments)}}
function use(g){g.call(null)}
const partial=wrap(use);
partial(fn);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", args4)], "f.apply(this,arguments)"),
        BTreeSet::from(["function use(g){g.call(null)}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", args4)], "g.call(null)"),
        BTreeSet::from(["function fn(){return 1}".to_string()])
    );

    // Sibling fixed indices past declared formals stay distinct (no cross-position pollution).
    let sibling_positions = r#"
function first(){return 1}
function second(){return 2}
function run(){const f=arguments[0]; const g=arguments[1]; f.call(null); g.call(null);}
run(first, second);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", sibling_positions)], "f.call(null)"),
        BTreeSet::from(["function first(){return 1}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", sibling_positions)], "g.call(null)"),
        BTreeSet::from(["function second(){return 2}".to_string()])
    );

    // Arrow captures enclosing function's `arguments`.
    let arrow_capture = r#"
function fn(){return 1}
function run(){const inner=()=>arguments[0].call(null); inner();}
run(fn);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", arrow_capture)], "arguments[0].call(null)"),
        BTreeSet::from(["function fn(){return 1}".to_string()])
    );

    // Explicit rest parameter plus arguments[0] still works without shifting rest.
    let explicit_rest = r#"
function fn(){return 1}
function run(...xs){const f=arguments[0]; f.call(null); xs[0]();}
run(fn);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", explicit_rest)], "f.call(null)"),
        BTreeSet::from(["function fn(){return 1}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", explicit_rest)], "xs[0]()"),
        BTreeSet::from(["function fn(){return 1}".to_string()])
    );

    // Null apply argument list, receiver `this`, result flow, and user-defined `.call` method.
    let call_semantics = r#"
class Box { m(){return 1} }
function target(){return 2}
function ownCall(){return 3}
function id(){return arguments[0]}
function invokeOnThis(){return arguments[0].call(this)}
function run(){
    const fn = function(){ return this.m(); };
    invokeOnThis.call(new Box(), fn);
    const r = id.call(null, target);
    r.apply(null, null);
    const custom = { call: ownCall };
    custom.call(null);
}
run();
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", call_semantics)], "this.m()"),
        BTreeSet::from(["m(){return 1}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", call_semantics)], "r.apply(null, null)"),
        BTreeSet::from(["function target(){return 2}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", call_semantics)], "custom.call(null)"),
        BTreeSet::from(["function ownCall(){return 3}".to_string()])
    );
}

#[test]
fn dynamic_table_and_nested_reads_propagate_callables() {
    // Direct dynamic call, extracted dynamic call, and preserved fixed-key precision.
    let table = r#"
function a(){return 1} function b(){return 2}
const t = {a, b};
export function run(k){ t[k](); const f = t[k]; f(); t.a(); }
"#;
    let both = BTreeSet::from([
        "function a(){return 1}".to_string(),
        "function b(){return 2}".to_string(),
    ]);
    assert_eq!(resolved_targets_at(&[("main.js", table)], "t[k]()"), both);
    assert!(complete_targets_at(&[("main.js", table)], "t[k]()").is_empty());
    assert_eq!(resolved_targets_at(&[("main.js", table)], "f()"), both);
    assert!(complete_targets_at(&[("main.js", table)], "f()").is_empty());
    assert_eq!(
        resolved_targets_at(&[("main.js", table)], "t.a()"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );

    // Nested record extracted by dynamic key then invoked by named property.
    let row = r#"
function a(){return 1} function b(){return 2}
const t = {a:{validator:a}, b:{validator:b}};
export function run(k){ const r = t[k]; r.validator(1); }
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", row)], "r.validator(1)"),
        both
    );
    assert!(complete_targets_at(&[("main.js", row)], "r.validator(1)").is_empty());

    // Multi-hop table -> array -> pushed record -> indexed read -> named property call.
    let chain = r#"
function a(){return 1} function b(){return 2}
const t = {a:[a], b:[b]};
export function run(k, i){
    const validators = [];
    const f = t[k][i];
    validators.push({validator: f});
    const r = validators[i];
    r.validator(1);
}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", chain)], "r.validator(1)"),
        both
    );
    assert!(complete_targets_at(&[("main.js", chain)], "r.validator(1)").is_empty());

    // Object.entries on a parameter-aliased object.
    let entry_alias = r#"
function a(){return 1} function b(){return 2}
function get(t, i){ const [k, f] = Object.entries(t)[i]; f(); }
get({a, b}, globalThis.i);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", entry_alias)], "f()"),
        both
    );

    // Dynamic table lookup forwarded through .call and .apply.
    let forward4 = r#"
function a(){return 1} function b(){return 2}
const t = {a, b};
export function run(k){ const f = t[k]; f.call(null); f.apply(null, []); }
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", forward4)], "f.call(null)"),
        both
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", forward4)], "f.apply(null, [])"),
        both
    );

    // Unrelated tables with identical keys must not mix.
    let separate_tables = r#"
function a(){return 1} function b(){return 2}
const t1 = {run: a};
const t2 = {run: b};
export function go(k){ t1[k](); }
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", separate_tables)], "t1[k]()"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );

    // Dynamic property write flows into later dynamic read.
    let dynamic_write = r#"
function a(){return 1}
const t = {};
export function go(k, j){ t[k] = a; t[j](); }
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", dynamic_write)], "t[j]()"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );

    // A table is an object's own properties, not what it inherits.
    let inherited_vs_enum = r#"
function a(){return 1} function b(){return 2}
const proto = {a};
const t = Object.create(proto);
t.b = b;
export function go(k, i){
    t[k]();
    const v = Object.values(t)[i];
    v();
}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", inherited_vs_enum)], "t[k]()"),
        BTreeSet::from(["function b(){return 2}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", inherited_vs_enum)], "v()"),
        BTreeSet::from(["function b(){return 2}".to_string()])
    );

    // Getter returns its result, not the getter function itself.
    let getter_table = r#"
function a(){return 1}
const t = { get g(){ return a; } };
export function go(k){ t[k](); }
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", getter_table)], "t[k]()"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );

    // Single-candidate dynamic table stays open (never exact/complete).
    let single_open = r#"
function a(){return 1}
const t = {a};
export function go(k){ t[k](); }
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", single_open)], "t[k]()"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );
    assert!(complete_targets_at(&[("main.js", single_open)], "t[k]()").is_empty());

    // No private field exposure and no Map entry leakage; Object.values sees
    // only own enumerable public properties (neither prototype methods nor private).
    let isolation = r#"
function a(){return 1}
class Box {
    #secret = () => 10;
    pub = () => 20;
    run(k){ this[k](); }
}
const m = new Map([["a", a]]);
export function go(k, i){
    const b = new Box();
    b.run(k);
    const v = Object.values(b)[i];
    v();
    m[k]();
}
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", isolation)], "this[k]()"),
        BTreeSet::from(["() => 20".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", isolation)], "v()"),
        BTreeSet::from(["() => 20".to_string()])
    );
    assert!(resolved_targets_at(&[("main.js", isolation)], "m[k]()").is_empty());
}

#[test]
fn nested_tables_keep_every_element_the_literal_supplies() {
    let source = r#"
function a(){return 1} function b(){return 2} function c(){return 3}
const others = [c];
const spread = {x: [...others, a, b]};
const rows = {x: {i: a}, y: {i: b}};
export function run(k, i){
    const f = spread[k][i];
    f();
    rows[k][i]();
}
"#;
    let files = [("main.js", source)];
    assert_eq!(
        resolved_targets_at(&files, "f();"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
            "function c(){return 3}".to_string(),
        ])
    );
    assert_eq!(
        resolved_targets_at(&files, "rows[k][i]()"),
        BTreeSet::from([
            "function a(){return 1}".to_string(),
            "function b(){return 2}".to_string(),
        ])
    );
    assert!(complete_targets_at(&files, "rows[k][i]()").is_empty());
}

/// Every handler calls the table again, as in an interpreter. The reads share
/// the members they find, so each adds a link rather than one per member.
#[test]
fn reads_of_one_table_share_its_members() {
    use crate::analysis_neutral::AnalysisHost;
    use crate::analysis_neutral::semantic_graph::constraints::ConstraintKind;

    let copies = |handlers: usize| {
        let table: String = (0..handlers)
            .map(|n| format!("k{n}(node) {{ return t[node.type](node.a); }},\n"))
            .collect();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(
            repo.path().join("main.js"),
            format!(
                "const t = {{\n{table}}};\nexport function run(n) {{ return t[n.type](n); }}\n"
            ),
        )
        .unwrap();
        crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
            .unwrap()
            .db
            .semantic_constraints()
            .iter()
            .filter(|constraint| matches!(constraint.kind, ConstraintKind::CopyEdge { .. }))
            .count()
    };
    let (some, twice) = (copies(50), copies(100));
    assert!(
        twice <= 2 * some,
        "{some} copies for 50 handlers, {twice} for 100"
    );
}

#[test]
fn forwarding_a_table_function_keeps_alternatives_and_own_properties() {
    let mixed = r#"
function a(){return 1} function b(){return 2}
const t = {a};
export function run(k, flag){
    const f = flag ? t[k] : b;
    f.call(null);
    f.apply(null, []);
}
"#;
    let both = BTreeSet::from([
        "function a(){return 1}".to_string(),
        "function b(){return 2}".to_string(),
    ]);
    for site in ["f.call(null)", "f.apply(null, [])"] {
        assert_eq!(resolved_targets_at(&[("main.js", mixed)], site), both);
        assert!(
            target_tiers_at(&[("main.js", mixed)], site)
                .values()
                .all(|tier| *tier == crate::analysis_neutral::calls::facts::ClaimTier::Conservative)
        );
    }

    // An own `call` property hides the method every function inherits.
    let shadowed = r#"
function a(){return 1} function b(){return 2}
a.call = b;
const t = {a};
export function run(k){ const f = t[k]; f.call(null); f.apply(null, []); }
"#;
    assert!(
        !resolved_targets_at(&[("main.js", shadowed)], "f.call(null)")
            .contains("function a(){return 1}")
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", shadowed)], "f.apply(null, [])"),
        BTreeSet::from(["function a(){return 1}".to_string()])
    );
}

#[test]
fn unknown_lists_name_a_table_function_without_binding_its_parameters() {
    let source = r#"
function visit(fn){ fn(); return fn; }
function other(fn){ fn(1); return fn; }
function inner(){return 1} function outer(){return 2}
const t = {visit};
function run(k, flag, args){
    const f = t[k];
    f.apply(null, args);
    const r = f(...args);
    r(3);
    const g = flag ? t[k] : other;
    g(...args);
    f.call(null, outer);
}
run(globalThis.k, globalThis.flag, [inner]);
"#;
    let files = [("main.js", source)];
    let visit = "function visit(fn){ fn(); return fn; }".to_string();
    let other = "function other(fn){ fn(1); return fn; }".to_string();
    for site in ["f.apply(null, args)", "f(...args)"] {
        assert_eq!(
            resolved_targets_at(&files, site),
            BTreeSet::from([visit.clone()])
        );
    }
    assert!(resolved_targets_at(&files, "r(3)").is_empty());
    // The positional argument reaches the parameter, the unknown list does
    // not. A function named without the table still receives the list.
    assert_eq!(
        resolved_targets_at(&files, "fn();"),
        BTreeSet::from(["function outer(){return 2}".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&files, "g(...args)"),
        BTreeSet::from([visit, other])
    );
    assert_eq!(
        resolved_targets_at(&files, "fn(1)"),
        BTreeSet::from(["function inner(){return 1}".to_string()])
    );
}

#[test]
fn private_field_receiver_from_constructor_parameter_reaches_exported_method() {
    use crate::analysis_neutral::calls::facts::ClaimTier;

    let exported = r#"
export class Client {
    lookupThing() { return 1; }
}
export class Observer {
    #client;
    constructor(c) { this.#client = c; }
    run() { this.#client.lookupThing(); }
}
"#;
    assert_eq!(
        target_tiers_at(&[("main.js", exported)], "this.#client.lookupThing()"),
        BTreeMap::from([(
            "lookupThing() { return 1; }".to_string(),
            ClaimTier::Conservative
        )])
    );
    assert!(complete_targets_at(&[("main.js", exported)], "this.#client.lookupThing()").is_empty());

    let copied_param = r#"
export class Client {
    lookupThing() { return 1; }
}
export class Observer {
    #client;
    constructor(c) {
        const ref = c;
        this.#client = ref;
    }
    run() { this.#client.lookupThing(); }
}
"#;
    assert_eq!(
        target_tiers_at(&[("main.js", copied_param)], "this.#client.lookupThing()"),
        BTreeMap::from([(
            "lookupThing() { return 1; }".to_string(),
            ClaimTier::Conservative
        )])
    );

    // Control: two concrete local clients stay separated (even when another client is exported).
    let concrete_clients = r#"
class ClientA {
    lookupThing() { return 1; }
}
export class ClientB {
    lookupThing() { return 2; }
}
class Observer {
    #client;
    constructor(c) { this.#client = c; }
    run() { this.#client.lookupThing(); }
}
new Observer(new ClientA()).run();
new ClientB().lookupThing();
"#;
    assert_eq!(
        resolved_targets_at(
            &[("main.js", concrete_clients)],
            "this.#client.lookupThing()"
        ),
        BTreeSet::from(["lookupThing() { return 1; }".to_string()])
    );
}

#[test]
fn self_bound_inherited_method_read_before_own_assignment() {
    use crate::analysis_neutral::calls::facts::ClaimTier;

    let self_bind = r#"
class Base {
    constructor() { this.go = this.go.bind(this); }
    go(fn) { fn(); }
}
class D extends Base {}
function run() { return 1; }
new D().go(run);
"#;
    assert_eq!(
        target_tiers_at(&[("main.js", self_bind)], "new D().go(run)"),
        BTreeMap::from([("go(fn) { fn(); }".to_string(), ClaimTier::Conservative)])
    );
    assert_eq!(
        target_tiers_at(&[("main.js", self_bind)], "fn()"),
        BTreeMap::from([(
            "function run() { return 1; }".to_string(),
            ClaimTier::Conservative
        )])
    );

    // Exported hierarchy with constructor self-bind (like Subscribable / QueriesObserver).
    let exported_self_bind = r#"
export class Base {
    constructor() { this.subscribe = this.subscribe.bind(this); }
    subscribe(fn) { fn(); }
}
export class Derived extends Base {
    start(cb) { this.subscribe(cb); }
}
function listener() { return 2; }
new Derived().start(listener);
"#;
    assert_eq!(
        target_tiers_at(&[("main.js", exported_self_bind)], "this.subscribe(cb)"),
        BTreeMap::from([(
            "subscribe(fn) { fn(); }".to_string(),
            ClaimTier::Conservative
        )])
    );
    assert!(
        resolved_targets_at(&[("main.js", exported_self_bind)], "fn()")
            .contains("function listener() { return 2; }")
    );

    // Detached read and copied property read of a self-bound method must keep
    // the original bound receiver so `this.helper()` still resolves.
    let detached_and_copied = r#"
class Base {
    constructor() { this.go = this.go.bind(this); }
    helper() { return 1; }
    go() { this.helper(); }
}
class D extends Base {}
const d = new D();
const f = d.go;
f();
const other = { go: d.go, helper() { return 2; } };
other.go();
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", detached_and_copied)], "f()"),
        BTreeSet::from(["go() { this.helper(); }".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", detached_and_copied)], "other.go()"),
        BTreeSet::from(["go() { this.helper(); }".to_string()])
    );
    assert_eq!(
        resolved_targets_at(&[("main.js", detached_and_copied)], "this.helper()"),
        BTreeSet::from(["helper() { return 1; }".to_string()])
    );

    // Negative control: own undefined initializer must not inherit Parent.go.
    let undefined_override = r#"
class Parent {
    go() { return 1; }
}
class D extends Parent {
    go = undefined;
}
new D().go();
"#;
    assert!(resolved_targets_at(&[("main.js", undefined_override)], "new D().go()").is_empty());
}

#[test]
fn a_static_private_member_belongs_to_its_own_constructor() {
    let source = r#"
class A {
    static #go() { return 1; }
    static #field = () => 2;
    static run() { this.#go(); this.#field(); A.#go(); }
}
class B extends A {}
B.run();
"#;
    let files = [("main.js", source)];
    // `this` is B here, which has neither member, so both calls throw.
    assert!(resolved_targets_at(&files, "this.#go()").is_empty());
    assert!(resolved_targets_at(&files, "this.#field()").is_empty());
    assert_eq!(
        resolved_targets_at(&files, "A.#go()"),
        BTreeSet::from(["#go() { return 1; }".to_string()])
    );
    let direct = source.replace("B.run();", "A.run();");
    assert_eq!(
        resolved_targets_at(&[("main.js", &direct)], "this.#go()"),
        BTreeSet::from(["#go() { return 1; }".to_string()])
    );
}

#[test]
fn bound_and_unbound_alternatives_each_keep_their_own_receiver() {
    let mixed = r#"
class A { constructor() { this.go = this.go.bind(this); } go() {} m() { return 1; } }
class B { go() { return this.m(); } m() { return 2; } }
function run(k) { const x = k ? new A() : new B(); return x.go(); }
run(true);
run(false);
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", mixed)], "this.m()"),
        BTreeSet::from(["m() { return 2; }".to_string()])
    );

    let moved = r#"
class A { constructor() { this.go = this.go.bind(this); } go() { return this.m(); } m() { return 1; } }
class B { m() { return 2; } }
const x = new A();
const y = new B();
y.go = x.go;
y.go();
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", moved)], "this.m()"),
        BTreeSet::from(["m() { return 1; }".to_string()])
    );
}

#[test]
fn a_method_bound_to_another_object_runs_on_that_object() {
    let other = r#"
class A { constructor(x) { this.go = this.go.bind(x); } go() { return this.m(); } m() { return 1; } }
class B { m() { return 2; } }
new A(new B()).go();
"#;
    assert!(resolved_targets_at(&[("main.js", other)], "this.m()").contains("m() { return 2; }"));

    // The object's own method hides the inherited one when it is bound.
    for own in [
        "class A { constructor() { this.run = own; this.run = this.run.bind(this); } run() { return 1; } }",
        "class A { run = own; constructor() { this.run = this.run.bind(this); } run() { return 1; } }",
    ] {
        let source = format!("function own() {{ return 2; }}\n{own}\nnew A().run();\n");
        assert_eq!(
            resolved_targets_at(&[("main.js", &source)], "new A().run()"),
            BTreeSet::from(["function own() { return 2; }".to_string()]),
            "{own}"
        );
    }
}

/// A spread copies the fields of a constant declared later, also when a branch
/// or a `switch` chose the constant.
#[test]
fn a_spread_copies_the_fields_of_each_constant_a_local_may_hold() {
    for choose in [
        "switch (k) { case 1: o = {}; }",
        "if (k) o = {};",
        "try { t(k); o = {}; } catch {}",
    ] {
        let source = format!(
            "function a() {{ return 1; }}
function run(k) {{ let o = base; {choose} const p = {{ ...o }}; return p.m(); }}
const base = {{ m: a }};
run(0);
"
        );
        assert_eq!(
            resolved_targets_at(&[("main.js", &source)], "p.m()"),
            BTreeSet::from(["function a() { return 1; }".to_string()]),
            "{choose}"
        );
    }
}

/// A write that may not have run does not hide the method of the class. When
/// the object escapes, that method is not named, and the claim is not exact.
#[test]
fn a_possible_own_write_is_no_exact_target_beside_an_inherited_method() {
    for (hold, write, escape) in [
        ("const o = new K();", "if (k) o.m = a; o.m();", "out(o);"),
        ("const o = new K();", "o.m(); o.m = a;", "out(o);"),
        (
            "const o = new K();",
            "if (k) o.m = a; o.m();",
            "return { ...o };",
        ),
        (
            "const o = new K();",
            "if (k) o.m = a; o.m();",
            "return Object.assign({}, o);",
        ),
        (
            "let o = null; o = new K();",
            "if (k) o.m = a; o.m();",
            "out(o);",
        ),
        ("let o = null; o = new K();", "o.m(); o.m = a;", "out(o);"),
        (
            "let o = null; o = new K();",
            "if (k) o.m = a; o.m();",
            "return { ...o };",
        ),
        (
            "let o = null; o = new K();",
            "if (k) o.m = a; o.m();",
            "o = Object.assign({}, o);",
        ),
    ] {
        let source = format!(
            "import {{ out }} from 'elsewhere';
class K {{ m() {{ return 1; }} }}
function a() {{ return 2; }}
function run(k) {{ {hold} {write} {escape} }}
run(0); run(1);
"
        );
        let tiers = target_tiers_at(&[("main.js", &source)], "o.m()");
        assert!(
            tiers
                .iter()
                .all(|(_, tier)| *tier != crate::analysis_neutral::calls::facts::ClaimTier::Exact),
            "{hold} {write} {escape}"
        );
    }
}

/// A reassigned local keeps the fields written through its name, also when the
/// value it holds now comes from a call.
#[test]
fn a_spread_keeps_the_fields_known_by_the_name_of_a_local() {
    for (body, copy) in [
        ("o = norm(o);", "{ ...o }"),
        ("o = norm(o);", "Object.assign({}, o)"),
        ("o = norm(o); const q = o;", "{ ...q }"),
        (
            "o = norm(o); switch (k) { case 1: o = norm(o); }",
            "{ ...o }",
        ),
        ("o = norm(o); while (k--) { o = norm(o); }", "{ ...o }"),
        ("o = norm(o); try { o = norm(o); } catch {}", "{ ...o }"),
        ("o = norm(o), k++;", "{ ...o }"),
    ] {
        let source = format!(
            "function a() {{ return 1; }}
function norm(o) {{ o.z = 1; return o; }}
function run(k) {{ let o = {{ m: a }}; {body} return {copy}; }}
run(0).m();
"
        );
        assert_eq!(
            resolved_targets_at(&[("main.js", &source)], "run(0).m()"),
            BTreeSet::from(["function a() { return 1; }".to_string()]),
            "{body} {copy}"
        );
    }
}

/// A copy of a reassigned local also has the fields of a value the rows cannot
/// see into, beside those known by the name of the local.
#[test]
fn a_copy_of_a_reassigned_local_keeps_the_fields_of_a_call_result() {
    use crate::analysis_neutral::calls::facts::ClaimTier;

    for body in [
        "let o = { x: 1 }; o = make(k); o = Object.assign({}, o);",
        "let o = { x: 1 }; o = make(k); o = { ...o };",
        "let o = { x: 1 }; if (k) o = make(k); o = Object.assign({}, o);",
        "let o = { x: 1 }; o = k ? make(k) : { y: 2 }; o = { z: 1, ...o };",
        "let o = { x: 1 }; o = make(k); const c = o; o = Object.assign({ y: 2 }, c);",
    ] {
        let source = format!(
            "function a() {{ return 1; }}
function make() {{ return {{ m: a }}; }}
function run(k) {{ {body} return o.m(); }}
run(1);
"
        );
        assert_eq!(
            target_tiers_at(&[("main.js", &source)], "o.m()"),
            BTreeMap::from([(
                "function a() { return 1; }".to_string(),
                ClaimTier::Conservative
            )]),
            "{body}"
        );
    }
}

/// An array a reassigned local holds is no fresh literal: a helper may have
/// replaced its elements before they are passed on.
#[test]
fn an_array_held_by_a_local_passes_the_elements_written_through_an_alias() {
    let source = "
function a() { return 1; }
function b() { return 2; }
function swap(list) { list[0] = b; }
function call(f) { f(); }
let o = null; o = [a]; swap(o); call.apply(null, o);
";
    assert!(
        resolved_targets_at(&[("main.js", source)], "f()").contains("function b() { return 2; }")
    );
}

/// Only the class whose instance `this` is can hide its inherited method.
#[test]
fn a_field_of_an_outer_class_does_not_hide_an_inherited_method() {
    let source = r#"
class Panel {
    onClick = () => {};
    make() {
        class Button {
            constructor() { this.onClick = this.onClick.bind(this); }
            onClick() { return 1; }
        }
        return new Button();
    }
}
new Panel().make().onClick();
"#;
    assert_eq!(
        resolved_targets_at(&[("main.js", source)], "new Panel().make().onClick()"),
        BTreeSet::from(["onClick() { return 1; }".to_string()])
    );
}

#[test]
fn a_forwarded_call_names_the_field_it_reads_from_a_table_record() {
    let source = r#"
function a() { return 1; }
function b() { return 2; }
function c() { return 3; }
const t = { x: { go: a, no: b } };
export function run(k, d) {
    const f = t[k].go;
    f.call(null);
    f.apply(null, []);
    const g = d ? t[k].go : c;
    g.call(null);
}
"#;
    let files = [("main.js", source)];
    let a = "function a() { return 1; }".to_string();
    let c = "function c() { return 3; }".to_string();
    for site in ["f.call(null)", "f.apply(null, [])"] {
        assert_eq!(
            resolved_targets_at(&files, site),
            BTreeSet::from([a.clone()])
        );
    }
    assert_eq!(
        resolved_targets_at(&files, "g.call(null)"),
        BTreeSet::from([a, c])
    );
}

#[test]
fn forwarded_arguments_keep_their_positions_unless_the_function_changes_them() {
    let run = |body: &str| {
        let source = format!(
            "function a() {{ return 1; }}\nfunction b() {{ return 2; }}\nfunction invoke(f) {{ f(); f.call(null); }}\nfunction pass() {{ {body} }}\npass(b, a);\n"
        );
        ["f()", "f.call(null)"].map(|site| resolved_targets_at(&[("main.js", &source)], site))
    };
    let a = "function a() { return 1; }".to_string();
    let b = "function b() { return 2; }".to_string();
    assert_eq!(
        run("return invoke.apply(null, arguments);"),
        [BTreeSet::from([b.clone()]), BTreeSet::from([b.clone()])]
    );
    // A mutation can move any value to the first position.
    let both = BTreeSet::from([a.clone(), b]);
    assert_eq!(
        run("Array.prototype.shift.call(arguments); return invoke.apply(null, arguments);"),
        [both.clone(), both]
    );

    // Assigning the name replaces the values of the call.
    for body in [
        "arguments = [b]; return arguments[0]();",
        "const set = () => { arguments = [b]; }; set(); return arguments[0]();",
    ] {
        let source = format!(
            "function a() {{ return 1; }}\nfunction b() {{ return 2; }}\nfunction pass() {{ {body} }}\npass(a);\n"
        );
        assert!(
            complete_targets_at(&[("main.js", &source)], "arguments[0]()").is_empty(),
            "{body}"
        );
        assert!(
            !resolved_targets_at(&[("main.js", &source)], "arguments[0]()").contains(&a),
            "{body}"
        );
    }
}

#[test]
fn mixed_callee_preserves_strong_pre_heuristic_evidence() {
    use crate::analysis_neutral::calls::facts::ClaimTier;

    let mixed_apply_args = r#"
function fallback() { return 1; }
function user() { return 2; }
function process(f) {
    let cb = f;
    if (globalThis.b) cb = fallback;
    cb();
}
function pass(...list) {
    process(...list);
}
pass(user);
"#;
    assert_eq!(
        target_tiers_at(&[("main.js", mixed_apply_args)], "cb()"),
        BTreeMap::from([
            (
                "function fallback() { return 1; }".to_string(),
                ClaimTier::Conservative
            ),
            (
                "function user() { return 2; }".to_string(),
                ClaimTier::Apart
            ),
        ])
    );

    assert!(complete_targets_at(&[("main.js", mixed_apply_args)], "cb()").is_empty());

    // Control: copied callee preserves pre-heuristic tier.
    let copied_callee = r#"
function fallback() { return 1; }
function user() { return 2; }
function process(f) {
    let cb = f;
    if (globalThis.b) cb = fallback;
    const g = cb;
    g();
}
function pass(...list) {
    process(...list);
}
pass(user);
"#;
    assert_eq!(
        target_tiers_at(&[("main.js", copied_callee)], "g()"),
        BTreeMap::from([
            (
                "function fallback() { return 1; }".to_string(),
                ClaimTier::Conservative
            ),
            (
                "function user() { return 2; }".to_string(),
                ClaimTier::Apart
            ),
        ])
    );

    // Control: direct spread preserves strong alternative.
    let direct_spread = r#"
function fallback() { return 1; }
function user() { return 2; }
function process(f) {
    let cb = f;
    if (globalThis.b) cb = fallback;
    cb();
}
const xs = [];
xs.push(user);
process(...xs);
"#;
    let direct_tiers = target_tiers_at(&[("main.js", direct_spread)], "cb()");
    assert_eq!(
        direct_tiers.get("function fallback() { return 1; }"),
        Some(&ClaimTier::Conservative)
    );
    assert_eq!(
        direct_tiers.get("function user() { return 2; }"),
        Some(&ClaimTier::Apart)
    );

    // Control: bound callee preserves strong alternative.
    let bound_callee = r#"
function fallback() { return 1; }
function user() { return 2; }
function process(f) {
    let cb = f;
    if (globalThis.b) cb = fallback;
    const g = cb.bind(null);
    g();
}
function pass(...list) {
    process(...list);
}
pass(user);
"#;
    let bound_tiers = target_tiers_at(&[("main.js", bound_callee)], "g()");
    assert_eq!(
        bound_tiers.get("function fallback() { return 1; }"),
        Some(&ClaimTier::Conservative)
    );
    assert_eq!(
        bound_tiers.get("function user() { return 2; }"),
        Some(&ClaimTier::Conservative)
    );

    // Heuristic value propagated one hop further through a call and a return
    // must remain heuristic (Apart) beside a restored conservative alternative.
    let one_hop_heuristic = r#"
function fallback() { return 1; }
function user() { return 2; }
function id(x) { return x; }
function sink(f) {
    let cb = f;
    if (globalThis.b) cb = fallback;
    cb();
}
function relay(g) {
    const h = id(g);
    sink(h);
}
function pass(...list) {
    relay(...list);
}
pass(user);
"#;
    assert_eq!(
        target_tiers_at(&[("main.js", one_hop_heuristic)], "cb()"),
        BTreeMap::from([
            (
                "function fallback() { return 1; }".to_string(),
                ClaimTier::Conservative
            ),
            (
                "function user() { return 2; }".to_string(),
                ClaimTier::Apart
            ),
        ])
    );
}
