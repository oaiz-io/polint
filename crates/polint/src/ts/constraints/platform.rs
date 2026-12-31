//! Validated platform behaviors embedded in the engine, independent of a repository.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use serde::Deserialize;

pub(crate) use crate::analysis_neutral::adaptation::platform::{SOURCE, digest};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Platform {
    schema_version: u32,
    #[serde(default)]
    pub(super) array_prototype: BTreeSet<String>,
    pub(crate) methods: Vec<Method>,
    pub(crate) app: Option<App>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct App {
    pub(crate) globals: Vec<String>,
    pub(crate) jsx_event_prefix: String,
    pub(crate) jsx_component: String,
    pub(crate) jsx_event: String,
    pub(crate) jsx_factory: String,
    pub(crate) jsx_runtime: Vec<String>,
    pub(crate) factories: Vec<Factory>,
    pub(crate) callbacks: Vec<Callback>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Factory {
    /// The calls that give the object, and the name its methods go by.
    pub(crate) names: Vec<String>,
    /// The types of the object. A value with one of them written for it goes by the same
    /// name, but a type is only what the program claims. So a row with types has a name
    /// of its own, and says nothing of an object that is seen to be made.
    #[serde(default)]
    pub(crate) types: Vec<String>,
    pub(crate) result: String,
    /// Without any the result is a function itself.
    pub(crate) methods: Vec<String>,
    /// Only the data flow reads the row; see [`super::described::Library`].
    #[serde(default)]
    pub(crate) flow: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Callback {
    pub(crate) names: Vec<String>,
    /// Only the data flow reads the row.
    #[serde(default)]
    pub(crate) flow: bool,
    pub(crate) paths: Vec<String>,
    /// The argument that is the function, or the object that has it.
    #[serde(default)]
    pub(crate) param: usize,
    pub(crate) descend: Option<String>,
    #[serde(default)]
    pub(crate) identity: bool,
    /// What the function gets and what the call gives back, as for a method. The
    /// data flow reads it; the call graph needs only the paths.
    pub(crate) value: Option<Method>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Method {
    #[serde(default)]
    pub(crate) names: Vec<String>,
    #[serde(default)]
    pub(crate) calls: Vec<Invocation>,
    #[serde(default)]
    pub(crate) returns: Vec<String>,
    #[serde(default)]
    pub(crate) stores: Vec<Store>,
    pub(crate) allocate: Option<String>,
    pub(crate) operation: Option<Operation>,
    pub(crate) elements_from: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Invocation {
    #[serde(default)]
    pub(crate) scheduled: bool,
    pub(crate) param: usize,
    #[serde(default)]
    pub(crate) args: Vec<String>,
    pub(crate) this: Option<String>,
    pub(crate) args_from: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Store {
    pub(crate) base: String,
    pub(crate) field: String,
    pub(crate) value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    ForwardCall,
    ForwardApply,
    Bind,
    Reduce,
    Assign,
    DefineProperty,
    OwnDescriptor,
    OwnDescriptors,
    GetProperty,
    SetProperty,
    SetPrototype,
    DefineProperties,
    Create,
    EventRegister,
    EventEmit,
    Executor,
    ArrayFrom,
    ArrayCopy,
    ArrayMutation,
    Concat,
    Stringify,
    Values,
    Entries,
    FromEntries,
    IteratorEntries,
    IteratorValues,
    IteratorValuesOrEntries,
    Collection,
    PromiseRace,
    PromiseAll,
    PromiseAllSettled,
    Flatten,
    /// A value and the function that replaces it.
    State,
    SetState,
}

/// Invalid embedded data disables modeling instead of risking an exact claim.
pub(crate) fn embedded() -> Option<&'static Platform> {
    static MODEL: OnceLock<Option<Platform>> = OnceLock::new();
    MODEL.get_or_init(|| parse(SOURCE).ok()).as_ref()
}

/// Whether one of the modules a program imports has rows only the data flow reads.
/// Without one no call gets a name from them.
pub(crate) fn names_calls_for_flows<'a>(mut modules: impl Iterator<Item = &'a str>) -> bool {
    let app = embedded().and_then(|platform| platform.app.as_ref());
    let factories = app.into_iter().flat_map(|app| &app.factories);
    let callbacks = app.into_iter().flat_map(|app| &app.callbacks);
    let names = factories.filter(|row| row.flow).map(|row| &row.names);
    let names = names.chain(callbacks.filter(|row| row.flow).map(|row| &row.names));
    let named: BTreeSet<&str> = names
        .flatten()
        .filter_map(|name| Some(name.split_once('#')?.0))
        .collect();
    modules.any(|module| named.contains(module))
}

/// Whether the model has rows for a package.
pub(crate) fn describes_package(package: &str) -> bool {
    let app = embedded().and_then(|platform| platform.app.as_ref());
    let factories = app.into_iter().flat_map(|app| &app.factories);
    let callbacks = app.into_iter().flat_map(|app| &app.callbacks);
    let names = factories.map(|row| &row.names);
    let mut names = names.chain(callbacks.map(|row| &row.names)).flatten();
    names.any(|name| name.split_once('#').is_some_and(|it| it.0 == package))
}

/// The name the methods of a library's object go by, from the type written for it.
pub(crate) fn object_of_type(name: &str) -> Option<&'static str> {
    let app = embedded()?.app.as_ref()?;
    let mut rows = app.factories.iter();
    let row = rows.find(|row| row.types.iter().any(|ty| ty == name))?;
    Some(&row.result)
}

/// The row of the object a method is of: `sdk#client.from` is one of `sdk#client`.
pub(crate) fn object_of_method(name: &str) -> Option<&'static Factory> {
    let app = embedded()?.app.as_ref()?;
    app.factories.iter().find(|row| {
        let method = name.strip_prefix(&row.result);
        method.is_some_and(|method| method.starts_with('.'))
    })
}

fn valid_value(value: &str, calls: usize) -> bool {
    let mut parts = value.split('.');
    let root = parts.next().unwrap_or_default();
    let root_valid = matches!(root, "$this" | "$result" | "$open" | "$prim")
        || root
            .strip_prefix("$param")
            .and_then(|p| p.parse::<usize>().ok())
            .is_some_and(|p| p < 256)
        || root
            .strip_prefix("$call")
            .and_then(|p| p.parse::<usize>().ok())
            .is_some_and(|p| p < calls);
    root_valid
        && parts.all(|part| {
            matches!(
                part,
                "$elements"
                    | "$fulfilled"
                    | "$rejected"
                    | "$keys"
                    | "value"
                    | "get"
                    | "set"
                    | "prototype"
            )
        })
}

fn parse(source: &str) -> Result<Platform, String> {
    let model: Platform = toml::from_str(source).map_err(|e| e.to_string())?;
    if model.schema_version != 1 || model.methods.is_empty() || model.methods.len() > 256 {
        return Err("unsupported platform schema or method count".into());
    }
    if let Some(app) = &model.app {
        let mut selectors = BTreeSet::new();
        if app.jsx_event_prefix.is_empty()
            || app.jsx_component == app.jsx_event
            || app.jsx_factory == app.jsx_component
            || app.jsx_factory == app.jsx_event
            || !app.jsx_factory.contains('#')
            || app.jsx_runtime.iter().any(|name| !name.contains('#'))
            || !app.jsx_component.contains('#')
            || !app.jsx_event.contains('#')
            || app.globals.iter().any(String::is_empty)
            || app.factories.iter().any(|f| {
                f.names.is_empty()
                    || f.names
                        .iter()
                        .chain(&f.types)
                        .any(|name| !name.contains('#'))
                    || !f.result.contains('#')
                    || f.methods.iter().any(String::is_empty)
            })
            || app.callbacks.iter().any(|c| {
                c.names.is_empty()
                    || (c.paths.is_empty() && (!c.identity || c.descend.is_some()))
                    || c.names
                        .iter()
                        .any(|n| !n.contains('#') || !selectors.insert(n))
            })
        {
            return Err("invalid app model".into());
        }
        for value in app.callbacks.iter().filter_map(|c| c.value.as_ref()) {
            // An object of a library has properties of its own names.
            check_method(value, |field| !field.is_empty() && !field.starts_with('$'))?;
        }
    }
    let mut names = BTreeSet::new();
    for method in &model.methods {
        if method.names.is_empty() {
            return Err("invalid platform method".into());
        }
        for name in &method.names {
            if !(name.starts_with("global:")
                || name.starts_with("member:")
                || name == "symbol:iterator"
                || name.starts_with("new:"))
                || !names.insert(name)
            {
                return Err(format!("invalid or duplicate platform selector {name}"));
            }
        }
        check_method(method, |field| matches!(field, "$proto" | "value"))?;
    }
    Ok(model)
}

/// Checks what a method does. `own_field` says which properties it can store beside
/// the elements, names and results every object can have.
fn check_method(method: &Method, own_field: impl Fn(&str) -> bool) -> Result<(), String> {
    if method.calls.len() > 8 {
        return Err("invalid platform method".into());
    }
    if method
        .allocate
        .as_deref()
        .is_some_and(|kind| !matches!(kind, "array" | "promise" | "object" | "collection"))
    {
        return Err("invalid allocation kind".into());
    }
    for (index, call) in method.calls.iter().enumerate() {
        if call.args_from.is_some_and(|position| position >= 256)
            || call.param >= 256
            || call
                .args
                .iter()
                .chain(call.this.iter())
                .any(|v| !valid_value(v, index))
        {
            return Err("invalid platform invocation".into());
        }
    }
    for value in &method.returns {
        if !valid_value(value, method.calls.len()) {
            return Err(format!("invalid return {value}"));
        }
    }
    for store in &method.stores {
        let field = store.field.as_str();
        if !valid_value(&store.base, method.calls.len())
            || !valid_value(&store.value, method.calls.len())
            || !(matches!(field, "$elements" | "$fulfilled" | "$rejected" | "$keys")
                || own_field(field))
        {
            return Err("invalid platform store".into());
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "lang-go", feature = "lang-typescript"))]
mod tests {
    use super::*;
    use crate::analysis_kernel::KernelOutput;
    use crate::analysis_neutral::calls::facts::{CallPrecision, CallTargetStatus, ClaimTier};
    use crate::analysis_neutral::ids::CallSiteId;

    #[test]
    fn embedded_schema_is_valid() {
        assert!(parse(SOURCE).is_ok());
    }

    #[test]
    fn invalid_versions_paths_and_fields_are_rejected() {
        for source in [
            SOURCE.replacen("schema_version = 1", "schema_version = 99", 1),
            SOURCE.replacen("$param0", "$param999", 1),
            format!("{SOURCE}\nunrecognized = true"),
        ] {
            assert!(parse(&source).is_err());
        }
    }

    #[test]
    fn identity_only_callback_rows_accept_empty_paths_without_descend() {
        let valid_identity = format!(
            "{SOURCE}\n[[app.callbacks]]\nnames = [\"demo#memoizeFn\"]\npaths = []\nidentity = true\n"
        );
        assert!(parse(&valid_identity).is_ok());

        let invalid_non_identity = format!(
            "{SOURCE}\n[[app.callbacks]]\nnames = [\"demo#emptyNonIdentity\"]\npaths = []\n"
        );
        assert!(parse(&invalid_non_identity).is_err());

        let invalid_identity_with_descend = format!(
            "{SOURCE}\n[[app.callbacks]]\nnames = [\"demo#emptyDescend\"]\npaths = []\nidentity = true\ndescend = \"$elements.children\"\n"
        );
        assert!(parse(&invalid_identity_with_descend).is_err());
    }

    #[test]
    fn use_callback_preserves_identity_without_scheduling_the_callback() {
        let source = r#"import {useCallback,useMemo,useEffect} from 'react';
function save(){} function calc(){} function setup(){}
export function View(){const cb=useCallback(save,[]);cb();useMemo(calc,[]);useEffect(setup,[])}"#;
        assert!(
            edges(source, "useCallback(save,[])").is_empty(),
            "useCallback must not invoke its callback: {:?}",
            edges(source, "useCallback(save,[])")
        );
        assert!(
            edges(source, "cb()")
                .iter()
                .any(|(target, _)| target == "function save(){}"),
            "returned callback must reach save: {:?}",
            edges(source, "cb()")
        );
        assert!(
            edges(source, "useMemo(calc,[])")
                .contains(&("function calc(){}".into(), CallPrecision::Conservative))
        );
        assert!(
            edges(source, "useEffect(setup,[])")
                .contains(&("function setup(){}".into(), CallPrecision::Conservative))
        );

        let discarded = r#"import React, { useCallback as memoFn } from "react";
const cjs = require("react").default;
function a() {} function b() {} function c() {} function d() {} function e() {}
export function Forms(args) {
    memoFn(a, []);
    React.useCallback(b, []);
    cjs.useCallback(c, []);
    const bound = memoFn.bind(null, d)([]);
    bound();
    const fwd = Function.prototype.call.bind(memoFn)(null, e, []);
    fwd();
    const spread = memoFn(...[a, []]);
    spread();
}"#;
        for call in [
            "memoFn(a, [])",
            "React.useCallback(b, [])",
            "cjs.useCallback(c, [])",
            "memoFn.bind(null, d)([])",
            "Function.prototype.call.bind(memoFn)(null, e, [])",
            "memoFn(...[a, []])",
        ] {
            assert!(
                edges(discarded, call).is_empty(),
                "{call} must not invoke its callback: {:?}",
                edges(discarded, call)
            );
        }
        assert!(
            edges(discarded, "bound()")
                .iter()
                .any(|(target, _)| target == "function d() {}")
        );
        assert!(
            edges(discarded, "fwd()")
                .iter()
                .any(|(target, _)| target == "function e() {}")
        );
        assert!(
            edges(discarded, "spread()")
                .iter()
                .any(|(target, _)| target == "function a() {}")
        );
    }

    /// Analyses `source` and finds the call written as `needle`.
    fn analyse(source: &str, needle: &str) -> (KernelOutput, CallSiteId) {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("main.js"), source).unwrap();
        let output =
            crate::analysis_kernel::test_support::run_kernel_for_repo_for_test(repo.path())
                .unwrap();
        let start = source.find(needle).unwrap() as u32;
        let site = output
            .db
            .call_sites()
            .iter()
            .find(|site| {
                site.span.start_byte == start && site.span.end_byte == start + needle.len() as u32
            })
            .unwrap_or_else(|| panic!("missing site {needle}"))
            .id;
        (output, site)
    }

    fn edges(source: &str, needle: &str) -> Vec<(String, CallPrecision)> {
        let (output, site) = analyse(source, needle);
        output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.site == site)
            .filter_map(|edge| {
                let target = output
                    .db
                    .functions()
                    .iter()
                    .find(|function| Some(function.id) == edge.target_function)?;
                Some((
                    source[target.span.start_byte as usize..target.span.end_byte as usize]
                        .to_string(),
                    edge.precision,
                ))
            })
            .collect()
    }

    #[test]
    fn builtin_callbacks_are_conservative_model_edges() {
        for (source, call, target) in [
            (
                "function cb() {} [1].forEach(cb);",
                "[1].forEach(cb)",
                "function cb() {}",
            ),
            (
                "function replacer(k, v) { return v; } JSON.stringify({}, replacer);",
                "JSON.stringify({}, replacer)",
                "function replacer(k, v) { return v; }",
            ),
            (
                "function tick() {} queueMicrotask(tick);",
                "queueMicrotask(tick)",
                "function tick() {}",
            ),
            (
                "function executor(resolve) { resolve(1); } new Promise(executor);",
                "new Promise(executor)",
                "function executor(resolve) { resolve(1); }",
            ),
        ] {
            let found = edges(source, call);
            assert!(
                found.contains(&(target.into(), CallPrecision::Conservative)),
                "{call}: {found:?}"
            );
        }
    }

    #[test]
    fn member_callbacks_and_function_forwarding_have_model_evidence() {
        for call in [
            "[1].map(cb)",
            "[1].filter(cb)",
            "[1, 2].reduce(cb, 0)",
            "[1].some(cb)",
            "[1].every(cb)",
            "[1].find(cb)",
            "[1, 2].sort(cb)",
            "'text'.replace('t', cb)",
            "Promise.resolve(1).then(cb)",
            "Promise.reject(1).catch(cb)",
            "Promise.resolve(1).finally(cb)",
            "setTimeout(cb, 0)",
            "Array.from([1], cb)",
            "cb.call(null)",
            "cb.apply(null, [])",
        ] {
            let source = format!("function cb() {{}} {call};");
            let found = edges(&source, call);
            assert!(
                found.contains(&("function cb() {}".into(), CallPrecision::Conservative)),
                "{call}: {found:?}"
            );
        }
    }

    #[test]
    fn timer_arguments_and_aggregate_results_keep_callable_values() {
        for body in [
            "function invoke(fn) { fn(); } setTimeout(invoke, 0, target);",
            "function invoke(fn) { fn(); } setImmediate(invoke, target);",
            "Promise.all([Promise.resolve(target)]).then(values => { const [fn] = values; fn(); });",
            "const [fn] = [[[target]]].flat(2); fn();",
        ] {
            let source = format!("function target() {{}} {body}");
            let found = edges(&source, "fn()");
            assert!(
                found
                    .iter()
                    .any(|(target, _)| target == "function target() {}"),
                "{body}: {found:?}"
            );
        }
    }

    #[test]
    fn data_properties_keep_exact_flow_through_the_model() {
        let source = "function target() {} const o = {}; Object.defineProperty(o, 'run', {value: target}); o.run();";
        assert!(
            edges(source, "o.run()")
                .iter()
                .any(|(target, _)| target == "function target() {}")
        );
    }

    #[test]
    fn reduce_cardinality_suppresses_callbacks_that_cannot_run() {
        use crate::analysis_api::SourceFile;
        use crate::internal_core::{FileId, Language};
        use std::path::PathBuf;
        for expression in ["[].reduce(cb)", "[].reduce(cb, 1)", "[1].reduce(cb)"] {
            let source = format!("function cb() {{}} {expression};");
            let file = SourceFile::new(
                FileId::from_raw(0),
                PathBuf::from("main.js"),
                "main.js".into(),
                Language::JavaScript,
                source.into(),
                "test".into(),
            );
            let flows = crate::ts::constraints::lower_ts_source_value_flows(&file);
            assert!(flows.lowered);
            assert!(
                flows.calls.iter().all(|call| call.model.is_none()),
                "{expression}"
            );
        }
    }

    const SEED_AND_INPUT: &str = "function seed() {}\nfunction input() {}\n";

    /// The functions the call written as `needle` may reach.
    fn reached(body: &str, needle: &str) -> BTreeSet<String> {
        edges(&format!("{SEED_AND_INPUT}{body}"), needle)
            .into_iter()
            .map(|(target, _)| target)
            .collect()
    }

    #[test]
    fn seeded_reductions_do_not_return_arbitrary_inputs() {
        let seed = BTreeSet::from(["function seed() {}".to_owned()]);
        for (call, expected) in [
            ("xs.reduce((a, x) => a, seed)()", &seed),
            ("xs.reduceRight((a, x) => a, seed)()", &seed),
            // An explicit undefined is a seed too.
            ("xs.reduce((a, x) => a, undefined)()", &BTreeSet::new()),
            // Arguments after the seed cannot replace it.
            ("xs.reduce((a, x) => a, seed, ...xs)()", &seed),
        ] {
            assert_eq!(
                &reached(&format!("const xs = [input];\n{call};"), call),
                expected,
                "{call}"
            );
        }
        assert_eq!(
            reached(
                "const xs = [input];\nxs.reduce((a, x) => { a(); return a; }, seed);",
                "a()"
            ),
            seed,
            "the callback receives the seed as its accumulator"
        );
    }

    #[test]
    fn reductions_keep_possible_inputs() {
        for (body, call) in [
            // The first input is the first accumulator.
            ("", "xs.reduce((a, x) => a)()"),
            // An empty spread can leave the seed out.
            ("const none = [];", "xs.reduce(...none, (a, x) => a)()"),
            ("const none = [];", "xs.reduce((a, x) => a, ...none)()"),
            // The callback returns its input.
            ("", "xs.reduce((a, x) => x, seed)()"),
            // The seed is an input.
            ("", "xs.reduce((a, x) => a, xs[0])()"),
        ] {
            let found = reached(&format!("const xs = [input];\n{body}\n{call};"), call);
            assert!(found.contains("function input() {}"), "{call}");
        }
        let replaced = "const xs = [input];
xs.reduce = function (f, a) { return f(this[0], a); };
xs.reduce((a, x) => { a(); return a; }, seed);";
        assert!(
            reached(replaced, "a()").contains("function input() {}"),
            "a replaced reduce calls the callback with an input"
        );
    }

    #[test]
    fn merging_reducers_name_what_the_inputs_hold() {
        let inputs = "const xs = [{run: seed, sub: {go: seed}}];
xs.push({run: input, sub: {go: input}});
const merge = (a, x) => ({...a, ...x});
function rest(...all) { return all.reduce((a, x) => ({...a, ...x}), {}); }";
        for (merged, call) in [
            // The model of a rest parameter makes this one heuristic.
            ("rest({run: input}, {stop: seed})", "r.run()"),
            ("xs.reduce((a, x) => ({...a, ...x}), {})", "r.run()"),
            ("xs.reduce((a, x) => ({...x, ...a}), {})", "r.run()"),
            ("xs.reduce((a, x) => ({...x, key: 1}), {})", "r.run()"),
            ("xs.reduce((a, x) => ({run: seed, ...x}), {})", "r.run()"),
            ("xs.reduce(merge, {})", "r.run()"),
            ("xs['reduce'](merge, {})", "r.run()"),
            (
                "xs.reduce((a, x) => ({...a, sub: {...a.sub, ...x.sub}}), {})",
                "r.sub.go()",
            ),
            // The seed holds the field itself.
            (
                "xs.reduce((a, x) => Object.assign(a, x), {run: seed})",
                "r.run()",
            ),
            (
                "xs.reduce((a, x) => { for (const k in x) a[k] = x[k]; return a; }, {})",
                "r.run()",
            ),
            (
                "xs.reduce((a, x) => { Object.keys(x).forEach((k) => { a[k] = x[k]; }); return a; }, {})",
                "r.run()",
            ),
        ] {
            let source = format!("{SEED_AND_INPUT}{inputs}\nconst r = {merged};\n{call};");
            let tier = if merged.starts_with("rest(") {
                ClaimTier::Apart
            } else {
                ClaimTier::Conservative
            };
            let found = edges(&source, call);
            assert!(
                found
                    .iter()
                    .any(|(target, precision)| target == "function input() {}"
                        && precision.tier() == tier),
                "{merged}"
            );
            assert!(
                found
                    .iter()
                    .all(|(_, precision)| precision.tier() != ClaimTier::Exact),
                "{merged}"
            );
        }
    }

    /// The accumulator can be an input the rows lost track of. The reducer
    /// then writes that input, so what it held before is no exact target.
    #[test]
    fn a_write_through_a_lost_alias_leaves_no_exact_claim_on_an_input() {
        let alias = "Array.prototype.slice.call(xs, 0)[0]";
        for reduction in [
            // The seed is an input.
            format!("const start = {alias}; xs.reduce((a, x) => Object.assign(a, x), start);"),
            "const start = xs.with(1, first)[0]; xs.reduce((a, x) => Object.assign(a, x), start);".into(),
            "const start = Object.fromEntries([[0, first]])[0]; xs.reduce((a, x) => Object.assign(a, x), start);".into(),
            format!("var start = {{}}; var start = {alias}; xs.reduce((a, x) => Object.assign(a, x), start);"),
            // The callback returns an input.
            format!("xs.reduce((a, x, i) => i === 0 ? {alias} : Object.assign(a, x), {{}});"),
            format!("xs.reduce((a, x) => a ? Object.assign(a, x) : {alias}, null);"),
            // Another method passes an input.
            "function replace(key) { xs[key] = (f, a) => f(first, a); } replace('reduce');
xs.reduce((a, x) => Object.assign(a, x), {run: input});".into(),
        ] {
            let source = format!(
                "{SEED_AND_INPUT}const first = {{run: seed}};
const xs = [first, {{run: input}}];
{reduction}
first.run();"
            );
            assert!(
                edges(&source, "first.run()")
                    .iter()
                    .all(|(_, precision)| precision.tier() != ClaimTier::Exact),
                "{reduction}"
            );
        }
    }

    /// The write can go through a field of the lost alias, to an object the
    /// program also reads by its own name.
    #[test]
    fn a_write_below_a_lost_alias_leaves_no_exact_claim_on_what_an_input_holds() {
        for write in [
            "Object.assign(a.sub, x.sub);",
            "for (const k in x.sub) a.sub[k] = x.sub[k];",
        ] {
            let source = format!(
                "{SEED_AND_INPUT}const inner = {{run: seed}};
const xs = [{{sub: inner}}, {{sub: {{run: input}}}}];
const start = Array.prototype.slice.call(xs)[0];
xs.reduce((a, x) => {{ {write} return a; }}, start);
inner.run();"
            );
            assert_eq!(
                edges(&source, "inner.run()")
                    .into_iter()
                    .map(|(target, precision)| (target, precision.tier()))
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from([("function seed() {}".to_owned(), ClaimTier::Conservative)]),
                "{write}"
            );
        }
    }

    /// An input can have the field from a prototype or from an object it was
    /// copied from, where the rows cannot name what was copied.
    #[test]
    fn a_write_below_a_lost_alias_leaves_no_exact_claim_on_an_inherited_or_copied_field() {
        for input in [
            "Object.create({sub: inner})",
            "new Holder()",
            "((o) => ({...o}))({sub: inner})",
            "((o) => Object.assign({}, o))({sub: inner})",
            "[{sub: inner}].map((o) => ({...o}))[0]",
            "new Options({sub: inner})",
        ] {
            let source = format!(
                "{SEED_AND_INPUT}const inner = {{run: seed}};
function Holder() {{}}
Holder.prototype.sub = inner;
class Options {{ constructor(o) {{ Object.assign(this, o); }} }}
const xs = [{input}, {{sub: {{run: input}}}}];
const start = Array.prototype.slice.call(xs)[0];
xs.reduce((a, x) => {{ Object.assign(a.sub, x.sub); return a; }}, start);
inner.run();"
            );
            let found = edges(&source, "inner.run()");
            assert!(!found.is_empty(), "{input}");
            for (_, precision) in found {
                assert_eq!(precision.tier(), ClaimTier::Conservative, "{input}");
            }
        }
    }

    /// The instances of a class share its methods. A reduction over them does
    /// not write the class.
    #[test]
    fn a_reduction_over_instances_keeps_the_exact_claims_on_their_class() {
        let source = format!(
            "{SEED_AND_INPUT}class Item {{ run() {{ return seed(); }} }}
const xs = [new Item(), new Item()];
xs.reduce((a, x) => a, 0);
new Item().run();"
        );
        let found = edges(&source, "new Item().run()");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.tier(), ClaimTier::Exact);
    }

    /// The mark on the inputs weakens claims only. Marked as rewritten, an
    /// array would lose the positions of its elements.
    #[test]
    fn a_reduction_does_not_mix_the_positions_of_its_input_arrays() {
        let found = reached(
            "const pair = [seed, input];
const xs = [pair];
xs.reduce((a, x) => a, {});
pair[0]();",
            "pair[0]()",
        );
        assert_eq!(found, BTreeSet::from(["function seed() {}".to_owned()]));
    }

    /// The model cannot see that a computed store replaced `reduce`, so the
    /// call in the callback may have a target it does not name.
    #[test]
    fn a_computed_override_of_reduce_leaves_the_accumulator_open() {
        let source = format!(
            "{SEED_AND_INPUT}function replace(xs, key) {{ xs[key] = (f, a) => f(xs[0], a); }}
const xs = [input];
replace(xs, 'reduce');
xs.reduce((a, x) => {{ a(); return a; }}, seed);"
        );
        let (output, site) = analyse(&source, "a()");
        let rows: Vec<_> = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.site == site)
            .collect();
        assert!(
            rows.iter()
                .any(|edge| edge.status == CallTargetStatus::Unresolved),
            "the call stays open"
        );
        assert!(
            rows.iter()
                .all(|edge| edge.precision.tier() != ClaimTier::Exact),
            "the call has no exact target"
        );
    }

    #[test]
    fn destructuring_a_spread_generator_keeps_element_flow() {
        let source = "function target() {} function* values() { yield target; } const [fn] = [...values()]; fn();";
        let found = edges(source, "fn()");
        assert!(
            found
                .iter()
                .any(|(target, _)| target == "function target() {}"),
            "{found:?}"
        );
    }

    #[test]
    fn binding_only_forwards_when_the_returned_function_is_called() {
        let source = "function target() {} const bound = target.bind(null); bound();";
        assert!(
            edges(source, "target.bind(null)")
                .iter()
                .all(|(target, _)| target != "function target() {}")
        );
        assert!(
            edges(source, "bound()")
                .contains(&("function target() {}".into(), CallPrecision::Conservative))
        );
    }

    #[test]
    fn partial_object_shapes_cannot_close_copied_fields() {
        for expression in [
            "Object.assign({}, condition ? {run: target} : unknown)",
            "Object.defineProperty({}, 'run', condition ? {value: target} : unknown)",
            "Object.defineProperties({}, condition ? {run: {value: target}} : unknown)",
            "Object.create(null, condition ? {run: {value: target}} : unknown)",
        ] {
            let source = format!("function target() {{}} const o = {expression}; o.run();");
            let found = edges(&source, "o.run()");
            assert!(
                found.iter().all(|(_, precision)| precision.tier()
                    != crate::analysis_neutral::calls::facts::ClaimTier::Exact),
                "{expression}: {found:?}"
            );
        }
    }

    #[test]
    fn event_names_keep_listener_sets_separate() {
        let source = "function one() {} function two() {} const emitter = new EventEmitter(); emitter.on('one', one); emitter.on('two', two); emitter.emit('one');";
        let found = edges(source, "emitter.emit('one')");
        assert!(
            found.contains(&("function one() {}".into(), CallPrecision::Conservative)),
            "{found:?}"
        );
        assert!(
            found
                .iter()
                .all(|(target, _)| target != "function two() {}"),
            "{found:?}"
        );
    }

    #[test]
    fn registering_a_listener_calls_the_new_listener_listeners() {
        let source = "function watch() {} function handler() {} const emitter = new EventEmitter(); emitter.on('newListener', watch); emitter.on('data', handler);";
        assert!(
            edges(source, "emitter.on('data', handler)")
                .iter()
                .any(|(target, _)| target == "function watch() {}"),
            "{:?}",
            edges(source, "emitter.on('data', handler)")
        );
        // The `newListener` event is emitted before the listener is added,
        // so registering one does not call it.
        assert!(
            edges(source, "emitter.on('newListener', watch)")
                .iter()
                .all(|(target, _)| target != "function watch() {}")
        );
    }

    #[test]
    fn builtin_receivers_do_not_call_same_named_user_functions() {
        let source = "function stringify() {} function cb() {} JSON.stringify({}, cb);";
        assert!(
            edges(source, "JSON.stringify({}, cb)")
                .iter()
                .all(|(target, _)| target != "function stringify() {}")
        );
    }

    #[test]
    fn shadowed_globals_keep_their_own_behavior() {
        let source =
            "const JSON = { stringify(value, cb) {} }; function cb() {} JSON.stringify({}, cb);";
        assert!(
            edges(source, "JSON.stringify({}, cb)")
                .iter()
                .all(|(target, _)| target != "function cb() {}")
        );
    }

    #[test]
    fn await_loads_fulfilled_callables() {
        let source = "function target() {} async function use() { const fn = await Promise.resolve(target); fn(); } use();";
        assert!(
            edges(source, "fn()")
                .iter()
                .any(|(target, _)| target == "function target() {}")
        );
    }
}
