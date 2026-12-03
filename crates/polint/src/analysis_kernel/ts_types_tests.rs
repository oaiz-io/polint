//! End-to-end checks for the TypeScript type-directed call-graph tier.
//!
//! The type step weighs the other tiers' answer last, so a check of what a
//! site resolves to reads every edge that answers it; a check of what the
//! checker alone claims reads the type tier's rows.
//!
//! These run the real Node sidecar against a real TypeScript compiler, so they
//! skip when neither is present. Set `POLINT_REQUIRE_TS_TYPESCRIPT=1` to make a
//! skip a failure instead, which is how the gated CI job runs them.

use std::path::{Path, PathBuf};

use crate::analysis_kernel::{AnalysisKernel, KernelInput};
use crate::analysis_neutral::refined_calls::facts::{RefinedCallConfidence, RefinedCallTier};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;

const REQUIRE_ENV: &str = "POLINT_REQUIRE_TS_TYPESCRIPT";

/// Whether `edge` is part of the refined answer at its site: a resolved edge
/// in the exact or the conservative tier.
fn answers(edge: &crate::analysis_neutral::refined_calls::facts::RefinedCallEdgeFact) -> bool {
    use crate::analysis_neutral::calls::facts::{CallTargetStatus, ClaimTier};
    edge.status == CallTargetStatus::Resolved && edge.precision.tier() <= ClaimTier::Conservative
}

/// A TypeScript package directory this host can hand to the sidecar, or `None`
/// when the host has no compiler.
fn available_typescript() -> Option<PathBuf> {
    if let Ok(configured) = std::env::var(crate::ts::types::process::TS_TYPESCRIPT_ENV)
        && !configured.trim().is_empty()
    {
        let path = PathBuf::from(configured.trim());
        if path.join("package.json").is_file() {
            return Some(path);
        }
    }
    // Walk up from this crate: a checkout that installed TypeScript anywhere
    // above the workspace can run these tests without further setup.
    let mut current = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
    loop {
        let candidate = current.join("node_modules").join("typescript");
        if candidate.join("package.json").is_file() {
            return Some(candidate);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn skip_without_typescript(test: &str) -> Option<PathBuf> {
    match available_typescript() {
        Some(path) => Some(path),
        None => {
            let message = format!(
                "SKIP {test}: no TypeScript compiler on this host; \
                 install `typescript` or set {} (set {REQUIRE_ENV}=1 to fail instead of skip)",
                crate::ts::types::process::TS_TYPESCRIPT_ENV
            );
            if std::env::var_os(REQUIRE_ENV).is_some() {
                panic!("{message}");
            }
            eprintln!("{message}");
            None
        }
    }
}

/// A repository whose interface-typed call cannot be resolved by name alone.
///
/// Two decoys carry the called name and must not be answers, so a resolver
/// that matched on the member name alone would fail here: `NeverBuilt`
/// implements the interface but nothing constructs it, and `WrongShape` is
/// constructed but its `greet` does not satisfy the interface.
fn write_dispatch_repo(root: &Path) {
    std::fs::write(
        root.join("tsconfig.json"),
        "{\"compilerOptions\":{\"strict\":true,\"target\":\"ES2022\",\
         \"module\":\"commonjs\"},\"include\":[\"src/**/*\"]}",
    )
    .expect("write tsconfig");
    std::fs::create_dir_all(root.join("src")).expect("create src");
    std::fs::write(
        root.join("src/shapes.ts"),
        "export interface Greeter {\n  greet(name: string): string;\n}\n\n\
         export class Loud implements Greeter {\n  greet(name: string): string {\n    \
         return `HELLO ${name}`;\n  }\n  louder(): Loud {\n    return this;\n  }\n}\n\n\
         export class Quiet implements Greeter {\n  greet(name: string): string {\n    \
         return `hi ${name}`;\n  }\n}\n\n\
         export class NeverBuilt implements Greeter {\n  greet(name: string): string {\n    \
         return `never ${name}`;\n  }\n}\n\n\
         export class WrongShape {\n  greet(): void {}\n}\n",
    )
    .expect("write shapes");
    std::fs::write(
        root.join("src/main.ts"),
        "import { Greeter, Loud, Quiet, WrongShape } from './shapes';\n\n\
         function run(greeter: Greeter, name: string): string {\n  \
         return greeter.greet(name);\n}\n\n\
         export function dispatch(loud: boolean): string {\n  \
         const greeter: Greeter = loud ? new Loud() : new Quiet();\n  \
         new WrongShape().greet();\n  \
         return run(greeter, 'world');\n}\n\n\
         export function chained(): string {\n  \
         return new Loud().louder().greet('chain');\n}\n\n\
         export function sloppy(anything: any): unknown {\n  \
         return anything.whatever();\n}\n",
    )
    .expect("write main");
}

/// Pins the compiler through configuration rather than the environment, so the
/// tests exercise the path a repository would actually use and stay safe to run
/// in parallel.
fn write_polint_config(root: &Path, typescript: &Path) {
    std::fs::write(
        root.join(".polint.toml"),
        format!(
            "[languages.ts]\ntypescript_path = \"{}\"\n",
            typescript.display().to_string().replace('\\', "/")
        ),
    )
    .expect("write .polint.toml");
}

fn run_dispatch_repo(root: &Path, typescript: &Path) -> crate::analysis_kernel::KernelOutput {
    write_polint_config(root, typescript);
    let loaded = load_config(root).expect("config loads");
    let cache = Cache::new("", false);
    let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: "config",
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("kernel should run")
}

#[test]
fn interface_dispatch_resolves_to_every_instantiated_implementation() {
    let Some(typescript) =
        skip_without_typescript("interface_dispatch_resolves_to_every_instantiated_implementation")
    else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    write_dispatch_repo(temp.path());

    let output = run_dispatch_repo(temp.path(), &typescript);

    let callsites = output.db.ts_type_callsites().len();
    assert!(
        callsites > 0,
        "the sidecar produced no call sites; provider diagnostics: {:?}",
        output.diagnostics
    );

    let typed = output
        .db
        .refined_call_edges()
        .iter()
        .filter(|edge| answers(edge))
        .collect::<Vec<_>>();
    assert!(
        !typed.is_empty(),
        "no answering edges with {callsites} sidecar call sites"
    );

    let functions = output
        .db
        .functions()
        .iter()
        .map(|function| (function.id, function.name.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let targets = typed
        .iter()
        .filter_map(|edge| edge.target_function)
        .filter_map(|id| functions.get(&id).cloned())
        .collect::<std::collections::BTreeSet<_>>();

    // `greeter.greet(name)` is typed by the interface, so both instantiated
    // implementations are candidates and neither is reachable by name alone.
    assert!(
        targets.contains("Loud.greet"),
        "interface dispatch missed Loud.greet; resolved targets: {targets:?}"
    );
    assert!(
        targets.contains("Quiet.greet"),
        "interface dispatch missed Quiet.greet; resolved targets: {targets:?}"
    );

    // The interface-typed site itself must not reach either decoy: one is
    // never constructed, the other does not satisfy the receiver's type. A
    // resolver matching on the member name alone would name both.
    let interface_site = output
        .db
        .ts_type_callsites()
        .iter()
        .find(|site| {
            site.relative_file.as_deref() == Some("src/main.ts")
                && site.status == crate::ts::types::facts::TsTypeCallStatus::Union
        })
        .expect("the interface-typed call is a union of implementations");
    let interface_targets = typed
        .iter()
        .filter(|edge| {
            interface_site
                .span
                .as_ref()
                .is_some_and(|span| edge_covers(edge, span, &output.db))
        })
        .filter_map(|edge| edge.target_function)
        .filter_map(|id| functions.get(&id).cloned())
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        !interface_targets.contains("NeverBuilt.greet"),
        "a class nobody constructs cannot receive the call: {interface_targets:?}"
    );
    assert!(
        !interface_targets.contains("WrongShape.greet"),
        "a class the receiver type does not admit cannot receive the call: {interface_targets:?}"
    );
}

/// A chained call and the call inside it begin at the same byte.
///
/// `new Loud().louder().greet('chain')` and its inner `new Loud().louder()`
/// share a start offset, so an identity keyed on the start alone would hand
/// the outer call the inner call's target — an edge the program does not have.
#[test]
fn a_chained_call_does_not_inherit_the_inner_call_s_target() {
    let Some(typescript) =
        skip_without_typescript("a_chained_call_does_not_inherit_the_inner_call_s_target")
    else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    write_dispatch_repo(temp.path());

    let output = run_dispatch_repo(temp.path(), &typescript);

    let functions = output
        .db
        .functions()
        .iter()
        .map(|function| (function.id, function.name.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let source = std::fs::read_to_string(temp.path().join("src/main.ts")).expect("read main");
    let outer_start = source
        .find("new Loud().louder().greet('chain')")
        .expect("the chained call is in the fixture") as u32;

    let sites = output
        .db
        .ts_type_callsites()
        .iter()
        .filter(|site| {
            site.relative_file.as_deref() == Some("src/main.ts")
                && site
                    .span
                    .as_ref()
                    .is_some_and(|span| span.start_byte == outer_start)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        sites.len(),
        3,
        "the chain is three calls that start at the same byte: {:?}",
        sites
            .iter()
            .map(|site| site.callsite.clone())
            .collect::<Vec<_>>()
    );

    let outer = sites
        .iter()
        .max_by_key(|site| site.span.as_ref().map(|span| span.end_byte).unwrap_or(0))
        .expect("the widest span is the outermost call");
    let outer_targets = output
        .db
        .refined_call_edges()
        .iter()
        .filter(|edge| answers(edge))
        .filter(|edge| {
            outer
                .span
                .as_ref()
                .is_some_and(|span| edge_covers(edge, span, &output.db))
        })
        .filter_map(|edge| edge.target_function)
        .filter_map(|id| functions.get(&id).cloned())
        .collect::<std::collections::BTreeSet<_>>();

    assert!(
        outer_targets.contains("Loud.greet"),
        "the chained call resolves to the method it names: {outer_targets:?}"
    );
    assert!(
        !outer_targets.contains("Loud.louder"),
        "the inner call's target must not appear on the outer call: {outer_targets:?}"
    );
}

#[test]
fn an_any_receiver_never_produces_a_confident_typed_edge() {
    let Some(typescript) =
        skip_without_typescript("an_any_receiver_never_produces_a_confident_typed_edge")
    else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    write_dispatch_repo(temp.path());

    let output = run_dispatch_repo(temp.path(), &typescript);

    let any_site = output
        .db
        .ts_type_callsites()
        .iter()
        .find(|site| site.status == crate::ts::types::facts::TsTypeCallStatus::AnyReceiver)
        .expect("anything.whatever() has an any receiver");

    let edges = output
        .db
        .refined_call_edges()
        .iter()
        .filter(|edge| {
            edge.tier == RefinedCallTier::TypeDirected
                && any_site
                    .span
                    .as_ref()
                    .is_some_and(|span| edge_covers(edge, span, &output.db))
        })
        .collect::<Vec<_>>();

    assert!(
        edges
            .iter()
            .all(|edge| edge.confidence == RefinedCallConfidence::Low),
        "an `any` receiver must never yield a confident typed edge"
    );
}

/// A JavaScript repository whose calls the checker types without choosing
/// what runs.
///
/// Each binding below holds a value the checker cannot vouch for at the call:
/// `reb` is reassigned elsewhere, `isFn` is whatever a factory returned,
/// `target.parse` is assigned in two places, and `this.missing()` names no
/// member at all. The remaining calls are ones the checker does answer: a
/// parenthesised function called where it is written, a constructor, `super`,
/// and methods declared once.
fn write_binding_repo(root: &Path) {
    std::fs::write(
        root.join("tsconfig.json"),
        "{\"compilerOptions\":{\"allowJs\":true,\"checkJs\":false,\"target\":\"ES2022\",\
         \"module\":\"commonjs\",\"noEmit\":true},\"include\":[\"src/**/*\"]}",
    )
    .expect("write tsconfig");
    std::fs::create_dir_all(root.join("src")).expect("create src");
    std::fs::write(
        root.join("src/cases.js"),
        "class Base {\n  constructor(n) { this.n = n; }\n  hello() { return this.n; }\n}\n\
         class Kid extends Base {\n  constructor() { super(1); }\n  \
         run() { return this.missing(); }\n}\n\
         function makeCheck(tag) { return function (v) { return typeof v === tag; }; }\n\
         const isFn = makeCheck('function');\n\
         let reb = function first() { return 1; };\n\
         function swap() { reb = function second() { return 2; }; }\n\
         const target = {};\n\
         target.parse = function parseA(v) { return v; };\n\
         function rebind() { target.parse = function parseB(v) { return -v; }; }\n\
         class Quiet extends Base {}\n\
         class Shape {\n  area() { return 0; }\n  describe() { return this.area(); }\n}\n\
         class Square extends Shape {\n  area() { return 4; }\n}\n\
         function helper() { return 0; }\n\
         const box = { close() { return 0; } };\n\
         function patch(thing) { thing.close = function closeLater() { return 1; }; }\n\
         function run() {\n  const kid = new Kid();\n  kid.run();\n  isFn(1);\n  reb();\n  \
         target.parse(1);\n  (function iife() { return 3; })();\n  new Quiet();\n  \
         new Square().describe();\n  box.close();\n  helper.extra();\n  return kid.hello();\n}\n\
         module.exports = { run, swap, rebind, patch };\n",
    )
    .expect("write cases");
}

/// The names of the targets the edges `counts` selects claim at the native call
/// whose span is exactly `needle` in `file`, split into exact and weaker claims.
fn claims_at(
    output: &crate::analysis_kernel::KernelOutput,
    counts: fn(&crate::analysis_neutral::refined_calls::facts::RefinedCallEdgeFact) -> bool,
    root: &Path,
    file: &str,
    needle: &str,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    use crate::analysis_neutral::calls::facts::CallPrecision;
    let source = std::fs::read_to_string(root.join(file)).expect("read source");
    let start = source
        .find(needle)
        .unwrap_or_else(|| panic!("{needle} is in {file}")) as u32;
    let end = start + needle.len() as u32;
    let site = output
        .db
        .call_sites()
        .iter()
        .find(|site| site.span.start_byte == start && site.span.end_byte == end)
        .unwrap_or_else(|| panic!("the syntax frontend records `{needle}` as a call"));
    let functions = output
        .db
        .functions()
        .iter()
        .map(|function| (function.id, function.name.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut exact = std::collections::BTreeSet::new();
    let mut weaker = std::collections::BTreeSet::new();
    for edge in output.db.refined_call_edges() {
        if !counts(edge) || edge.site != site.id {
            continue;
        }
        let Some(name) = edge
            .target_function
            .and_then(|id| functions.get(&id).cloned())
        else {
            continue;
        };
        if matches!(
            edge.precision,
            CallPrecision::Exact | CallPrecision::SetupAware
        ) {
            exact.insert(name);
        } else {
            weaker.insert(name);
        }
    }
    (exact, weaker)
}

#[test]
fn a_binding_that_can_hold_another_value_is_never_an_exact_answer() {
    let Some(typescript) =
        skip_without_typescript("a_binding_that_can_hold_another_value_is_never_an_exact_answer")
    else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    write_binding_repo(temp.path());

    let output = run_dispatch_repo(temp.path(), &typescript);
    let claims = |needle: &str| {
        claims_at(
            &output,
            |edge| edge.tier == RefinedCallTier::TypeDirected,
            temp.path(),
            "src/cases.js",
            needle,
        )
    };

    for needle in [
        "reb()",
        "isFn(1)",
        "target.parse(1)",
        "this.area()",
        "box.close()",
    ] {
        let (exact, _) = claims(needle);
        assert!(
            exact.is_empty(),
            "`{needle}` reads a binding that can hold another value, so no target is exact: \
             {exact:?}"
        );
    }
    for needle in ["this.missing()", "helper.extra()"] {
        let (exact, weaker) = claims(needle);
        assert!(
            exact.is_empty() && weaker.is_empty(),
            "`{needle}` calls a member nobody declares, so it has no typed target, least of \
             all its receiver: exact {exact:?}, weaker {weaker:?}"
        );
    }
}

#[test]
fn the_checker_leaves_an_answer_it_agrees_with_where_it_was() {
    let Some(typescript) =
        skip_without_typescript("the_checker_leaves_an_answer_it_agrees_with_where_it_was")
    else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    write_binding_repo(temp.path());

    let output = run_dispatch_repo(temp.path(), &typescript);
    let claims = |needle: &str| claims_at(&output, answers, temp.path(), "src/cases.js", needle);

    // Each call keeps the tier value flow gave it: the checker agrees with
    // these answers, so it neither moves nor adds to them. `super(1)` runs the
    // parent class's constructor, so the class it names is no mismatch.
    // `kid` reaches unknown code as the receiver of `this.missing()`, and its
    // class stores one `run` and one `hello`: each call reaches that method
    // unless outside code writes the field, so value flow claims it exactly
    // at a site it leaves open.
    for (needle, exact, conservative) in [
        ("new Kid()", Some("Kid"), None),
        ("new Quiet()", Some("Quiet"), None),
        ("kid.run()", Some("Kid.run"), None),
        ("kid.hello()", Some("Base.hello"), None),
        ("super(1)", Some("Base"), None),
    ] {
        let names = |name: Option<&str>| {
            name.into_iter()
                .map(str::to_string)
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(
            claims(needle),
            (names(exact), names(conservative)),
            "`{needle}` keeps its answer"
        );
    }
    let (exact, _) = claims_at(
        &output,
        answers,
        temp.path(),
        "src/cases.js",
        "function iife() { return 3; })()",
    );
    // Native extraction names a function expression no binding holds by its
    // span, whatever name the expression gives itself.
    let source = std::fs::read_to_string(temp.path().join("src/cases.js")).expect("read cases");
    let body = "function iife() { return 3; }";
    let start = source.find(body).expect("iife is in cases.js");
    assert_eq!(
        exact,
        std::collections::BTreeSet::from([format!(
            "<polint:anonymous:{start}:{}>",
            start + body.len()
        )]),
        "a function called where it is written runs exactly that function"
    );
}

fn write_runnable_repo(root: &Path) {
    std::fs::write(
        root.join("tsconfig.json"),
        "{\"compilerOptions\":{\"strict\":true,\"target\":\"ES2022\",\
         \"module\":\"commonjs\",\"noEmit\":true},\"include\":[\"src/**/*\"]}",
    )
    .expect("write tsconfig");
    std::fs::create_dir_all(root.join("src")).expect("create src");
    std::fs::write(
        root.join("src/base.ts"),
        "export class BaseError {\n  constructor(public message: string, public code: number) {}\n}\n\
         export const OK = <T>(value: T): { value: T } => ({ value });\n",
    )
    .expect("write base");
    std::fs::write(
        root.join("src/cases.ts"),
        "import { BaseError, OK } from './base';\n\
         export class KidError extends BaseError {\n  \
         constructor(message: string) { super(message, 1); }\n}\n\
         export function wrap(fn: (...args: number[]) => number) {\n  \
         return OK(async function (this: unknown, ...args: number[]) { return fn(...args); });\n}\n\
         export function run() { new KidError('x'); return wrap(() => 1); }\n",
    )
    .expect("write cases");
}

#[test]
fn the_checker_never_moves_an_answer_the_call_can_run() {
    let Some(typescript) =
        skip_without_typescript("the_checker_never_moves_an_answer_the_call_can_run")
    else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    write_runnable_repo(temp.path());

    let output = run_dispatch_repo(temp.path(), &typescript);
    // `super(...)` runs the parent class's constructor, and a generic arrow
    // runs at a call that passes its one argument: the checker's declarations
    // agree with both, so neither answer is moved off the exact tier.
    for (needle, target) in [
        ("super(message, 1)", "BaseError"),
        (
            "OK(async function (this: unknown, ...args: number[]) { return fn(...args); })",
            "OK",
        ),
    ] {
        let (exact, _) = claims_at(&output, answers, temp.path(), "src/cases.ts", needle);
        assert_eq!(
            exact,
            std::collections::BTreeSet::from([target.to_string()]),
            "`{needle}` keeps its exact answer"
        );
    }
}

/// Whether `edge` hangs off the native call site the sidecar span describes.
///
/// Both ends are compared: `new Loud().louder().greet('x')` is three calls that
/// begin at the same byte, and a start-only comparison would attribute every
/// one of their edges to all three.
fn edge_covers(
    edge: &crate::analysis_neutral::refined_calls::facts::RefinedCallEdgeFact,
    span: &crate::internal_core::Span,
    db: &crate::core::AnalysisDb,
) -> bool {
    db.call_sites()
        .iter()
        .find(|site| site.id == edge.site)
        .is_some_and(|site| {
            site.file == span.file
                && site.span.start_byte == span.start_byte
                && site.span.end_byte == span.end_byte
        })
}

#[test]
fn a_repository_the_type_tier_cannot_analyze_falls_back_instead_of_failing() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_dispatch_repo(temp.path());
    // No tsconfig means no TypeScript program, which is the same setup gap a
    // missing compiler produces and does not depend on what this host has
    // installed.
    std::fs::remove_file(temp.path().join("tsconfig.json")).expect("remove tsconfig");
    std::fs::write(
        temp.path().join(".polint.toml"),
        "[languages.ts]\ntype_sidecar = true\n",
    )
    .expect("write .polint.toml");

    let loaded = load_config(temp.path()).expect("config loads");
    let cache = Cache::new("", false);
    let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);
    let output = AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: "config",
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("an unusable type tier must not fail the run");

    assert!(output.db.ts_type_callsites().is_empty());
    assert!(
        !output.db.refined_call_edges().is_empty(),
        "the points-to and direct tiers must still answer without the type tier"
    );
    assert!(
        output
            .db
            .refined_call_edges()
            .iter()
            .all(|edge| edge.tier != RefinedCallTier::TypeDirected),
        "no typed edges may exist when the tier could not run"
    );
    // The repository named the tier, so the gap is reported rather than silent.
    assert!(
        output
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "polint/ts-types"),
        "a requested tier that could not run must be reported"
    );
}

/// Measurement harness: what the typed tier adds on a real repository, and
/// what it costs.
///
/// Ignored by default because it needs a repository to point at. Run it with:
///
/// ```sh
/// POLINT_TS_TYPES_MEASURE_REPO=/path/to/repo \
///   cargo test -p polint --lib --all-features \
///   analysis_kernel::ts_types_tests::measure_type_directed_tier \
///   -- --exact --ignored --nocapture
/// ```
///
/// The two configurations alternate inside one process, so a shared host's
/// load affects both arms equally instead of being attributed to whichever ran
/// second.
#[test]
#[ignore = "measurement harness: set POLINT_TS_TYPES_MEASURE_REPO"]
fn measure_type_directed_tier() {
    let Some(repo) = std::env::var_os("POLINT_TS_TYPES_MEASURE_REPO").map(PathBuf::from) else {
        eprintln!("SKIP measure_type_directed_tier: set POLINT_TS_TYPES_MEASURE_REPO");
        return;
    };
    let samples: usize = std::env::var("POLINT_TS_TYPES_MEASURE_SAMPLES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3);

    let mut on_times = Vec::new();
    let mut off_times = Vec::new();
    let mut last_on = None;
    let mut last_off = None;

    for sample in 0..samples {
        for enabled in [true, false] {
            let started = std::time::Instant::now();
            let output = measure_run(&repo, enabled);
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            if enabled {
                on_times.push(elapsed);
                last_on = Some(output);
            } else {
                off_times.push(elapsed);
                last_off = Some(output);
            }
            eprintln!("sample {sample} type_sidecar={enabled} wall_ms={elapsed:.0}",);
        }
    }

    let on = last_on.expect("at least one sample");
    let off = last_off.expect("at least one sample");
    report_tier_contribution("type_sidecar=on", &on);
    report_tier_contribution("type_sidecar=off", &off);

    let on_sites = resolved_sites(&on);
    let off_sites = resolved_sites(&off);
    let gained = on_sites.difference(&off_sites).count();
    let lost = off_sites.difference(&on_sites).count();
    eprintln!(
        "call sites with a resolved target, tier on:  {}",
        on_sites.len()
    );
    eprintln!(
        "call sites with a resolved target, tier off: {}",
        off_sites.len()
    );
    eprintln!("gained by the typed tier: {gained}");
    eprintln!("lost with the typed tier: {lost}");
    eprintln!(
        "wall ms median on={:.0} off={:.0}",
        median(&mut on_times.clone()),
        median(&mut off_times.clone())
    );
    for (key, value) in provider_counts(&on) {
        eprintln!("counter {key} = {value}");
    }
}

fn measure_run(repo: &Path, enabled: bool) -> crate::analysis_kernel::KernelOutput {
    std::fs::write(
        repo.join(".polint.toml"),
        format!("[languages.ts]\ntype_sidecar = {enabled}\n"),
    )
    .expect("write .polint.toml");
    let loaded = load_config(repo).expect("config loads");
    let cache = Cache::new("", false);
    let plan = AnalysisPlan::from_capability_names_for_test(&["calls"]);
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: "measure",
        rule_digest: "measure",
        plan: &plan,
        parallel: true,
    })
    .expect("kernel should run")
}

fn report_tier_contribution(label: &str, output: &crate::analysis_kernel::KernelOutput) {
    let mut by_tier: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for edge in output.db.refined_call_edges() {
        *by_tier.entry(format!("{:?}", edge.tier)).or_default() += 1;
    }
    eprintln!("--- {label} ---");
    eprintln!("files {}", output.db.files().len());
    eprintln!("call sites {}", output.db.call_sites().len());
    eprintln!("refined edges {}", output.db.refined_call_edges().len());
    eprintln!("ts type callsites {}", output.db.ts_type_callsites().len());
    eprintln!(
        "call sites the typed tier alone resolved {}",
        crate::analysis_neutral::refined_calls::ts_types::typed_tier_site_count(
            &crate::analysis_neutral::refined_calls::store::RefinedCallOutput {
                edges: output.db.refined_call_edges().to_vec(),
            }
        )
    );
    for (tier, count) in by_tier {
        eprintln!("tier {tier} = {count}");
    }
}

fn resolved_sites(
    output: &crate::analysis_kernel::KernelOutput,
) -> std::collections::BTreeSet<(u64, u64)> {
    output
        .db
        .refined_call_edges()
        .iter()
        .filter(|edge| {
            edge.status == crate::analysis_neutral::calls::facts::CallTargetStatus::Resolved
                && edge.target_function.is_some()
        })
        .filter_map(|edge| {
            let site = output
                .db
                .call_sites()
                .iter()
                .find(|site| site.id == edge.site)?;
            Some((u64::from(site.file.0), u64::from(site.span.start_byte)))
        })
        .collect()
}

fn provider_counts(
    output: &crate::analysis_kernel::KernelOutput,
) -> std::collections::BTreeMap<String, u64> {
    output
        .run_report
        .provider_telemetry
        .iter()
        .filter(|row| row.provider_id == "polint.ts.types")
        .flat_map(|row| row.counts.clone())
        .collect()
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|left, right| left.partial_cmp(right).expect("finite timings"));
    values[values.len() / 2]
}

/// Measurement harness: what one sidecar invocation costs cold and warm.
///
/// The whole-pipeline harness above runs with the cache disabled so both of its
/// arms stay comparable, which leaves the cached path unmeasured. This drives
/// the client directly against one cache directory, so the first pass is the
/// cold sidecar and the rest are the stored NDJSON being replayed.
///
/// ```sh
/// POLINT_TS_TYPES_MEASURE_REPO=/path/to/repo \
///   cargo test -p polint --lib --all-features --release \
///   analysis_kernel::ts_types_tests::measure_sidecar_cold_and_warm \
///   -- --exact --ignored --nocapture
/// ```
#[test]
#[ignore = "measurement harness: set POLINT_TS_TYPES_MEASURE_REPO"]
fn measure_sidecar_cold_and_warm() {
    let Some(repo) = std::env::var_os("POLINT_TS_TYPES_MEASURE_REPO").map(PathBuf::from) else {
        eprintln!("SKIP measure_sidecar_cold_and_warm: set POLINT_TS_TYPES_MEASURE_REPO");
        return;
    };
    let mut files = Vec::new();
    collect_ts_files(&repo, &repo, &mut files);
    files.sort();
    let config = crate::ts::types::lifecycle::TsTypesConfig::from_settings_files(
        &repo,
        &std::collections::BTreeMap::new(),
        &files,
    )
    .expect("lifecycle resolves");
    eprintln!(
        "discovered {} TS/JS files across {} project(s)",
        files.len(),
        config.projects.len()
    );

    let cache = tempfile::tempdir().expect("sidecar cache dir");
    let client = crate::ts::types::client::TsTypesClient::new(repo.clone(), &config);
    for pass in 0..3 {
        let started = std::time::Instant::now();
        let run = client
            .run_cached(&config, cache.path(), "measure-upstream")
            .expect("sidecar run");
        eprintln!(
            "pass {pass} ({}) wall_ms={:.0} rows={} sidecar_self_reported_ms={}",
            if pass == 0 { "cold" } else { "warm" },
            started.elapsed().as_secs_f64() * 1000.0,
            run.output.rows.len(),
            run.output.totals.elapsed_ms
        );
    }
}

/// Repository-relative TS/JS paths, skipping the directories a scan never
/// discovers.
fn collect_ts_files(root: &Path, directory: &Path, files: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if matches!(
                name.as_ref(),
                "node_modules" | ".git" | "lib" | "dist" | "tmp"
            ) {
                continue;
            }
            collect_ts_files(root, &path, files);
            continue;
        }
        let is_source = matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
        ) && !name.ends_with(".d.ts");
        if is_source && let Ok(relative) = path.strip_prefix(root) {
            files.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
}
