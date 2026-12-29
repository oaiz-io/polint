use super::super::format::{
    CORRECTIONS_SCHEMA_URL, FORMAT_VERSION, MadeBy, PackageVersion, load as load_files,
};
use super::*;
use crate::analysis_kernel::{AnalysisKernel, KernelInput};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::sdk::__private::FactView;
use crate::sdk::dataflow::{FlowAnswer, FlowSink, FlowSource, FlowSpec, FlowUnknown};
use crate::sdk::facts::{CallEdgeAlgorithm, CallEdgePrecision, CallGraph, CallGraphCallee};
use crate::sdk::policy::{EventPattern, PolicyPrecision, ReachQuery};

const DEP: &str = "\
function write(value) { return value; }
function save(value) { return write(value); }
function load(value) { return value; }
const table = { save, load };
function run(name, value) { return table[name](value); }
function direct(value) { return save(value); }
function member(value) { return table.save(value); }
function open(name, value) { return globalThis[name](value); }
function each(values) { return globalThis.visit(values, load); }
module.exports = { run, direct, member, open, each };
";
const APP: &str = "\
const dep = require('dep');
function entry(value) { return [dep.run('save', value), dep.direct(value), dep.member(value), dep.open('save', value), dep.each([value])]; }
entry(process.argv[2]);
";

/// A repository with an app and the made-up package `dep`.
struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().expect("tempdir"));
        repo.write(
            ".polint.toml",
            "[languages.ts]\nentries = [\"src/main.js\"]\nloader = \"node\"\n",
        );
        repo.write("src/main.js", APP);
        repo.install("node_modules/dep", "1.0.0", DEP);
        repo
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directories");
        std::fs::write(path, text).expect("write a file");
    }

    fn install(&self, root: &str, version: &str, source: &str) {
        self.write(
            &format!("{root}/package.json"),
            &format!(r#"{{"name":"dep","version":"{version}","main":"index.js"}}"#),
        );
        self.write(&format!("{root}/index.js"), source);
    }

    fn analyse(&self) -> AnalysisDb {
        self.analyse_for(
            &["calls", "control_flow", "dataflow", "call_graph"],
            &Cache::new("", false),
        )
    }

    fn analyse_for(&self, capabilities: &[&str], cache: &Cache) -> AnalysisDb {
        let loaded = load_config(self.0.path()).expect("config loads");
        let plan = AnalysisPlan::from_capability_names_for_test(capabilities);
        AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache,
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("the kernel runs")
        .db
    }

    /// Edges by the function and the text of the call and the target's name.
    fn edge(&self, call: (&str, &str), target: &str) -> Edge {
        let db = self.analyse();
        let install = "node_modules/dep";
        let files = db
            .files()
            .iter()
            .filter(|file| install_of(&file.relative_path).0 == install)
            .map(|file| (file.id, install_of(&file.relative_path).1.to_string()))
            .collect();
        let anchors = Anchors::build(&db, &files);
        let call = (0..anchors.calls.len())
            .map(|at| anchors.describe_call(at))
            .find(|described| described.within.function == call.0 && described.text == call.1)
            .unwrap_or_else(|| panic!("no call {call:?} among {:?}", names(&anchors)));
        let target = (0..anchors.functions.len())
            .map(|at| anchors.describe_function(at))
            .find(|described| described.function == target)
            .unwrap_or_else(|| panic!("no function {target} among {:?}", names(&anchors)));
        Edge {
            call,
            target,
            kind: None,
            evidence: Some("Read it.".to_string()),
        }
    }

    fn file(&self, made_by: MadeBy, added: Vec<Edge>, rejected: Vec<Edge>) -> CorrectionsFile {
        let install = Install::read(&self.0.path().join("node_modules/dep")).expect("dep");
        CorrectionsFile {
            version: FORMAT_VERSION,
            schema: CORRECTIONS_SCHEMA_URL.to_string(),
            polint: "0.1.0".to_string(),
            package: PackageVersion {
                name: install.name.clone(),
                version: install.version.clone(),
                digest: install.digest().expect("digest"),
            },
            made_by,
            added,
            rejected,
        }
    }

    fn correct(&self, name: &str, file: &CorrectionsFile) {
        self.write(
            &format!(".polint/corrections/{name}.json"),
            &serde_json::to_string_pretty(file).expect("serialize"),
        );
    }

    fn review(&self, added: Vec<Edge>, rejected: Vec<Edge>) {
        self.correct("review", &self.file(review(), added, rejected));
    }
}

fn names(anchors: &Anchors) -> Vec<String> {
    let functions = 0..anchors.functions.len();
    functions
        .map(|at| anchors.describe_function(at).function)
        .collect()
}

fn review() -> MadeBy {
    MadeBy::Review {
        who: "a reviewer".to_string(),
    }
}

fn recording() -> MadeBy {
    MadeBy::Recording {
        driver: "driver.mjs".to_string(),
        driver_sha256: "a".repeat(64),
        node: "v24.0.0".to_string(),
    }
}

const OPEN: (&str, &str) = ("open", "globalThis[name](value)");
const RUN: (&str, &str) = ("run", "table[name](value)");
const DIRECT: (&str, &str) = ("direct", "save(value)");
const MEMBER: (&str, &str) = ("member", "table.save(value)");
const EACH: (&str, &str) = ("each", "globalThis.visit(values, load)");

type Row = (
    String,
    String,
    CallEdgePrecision,
    CallEdgeAlgorithm,
    Option<String>,
);

fn rows<'a>(
    db: &AnalysisDb,
    edges: impl Iterator<Item = crate::sdk::facts::CallGraphEdge<'a>>,
) -> Vec<Row> {
    let name = |id| {
        let function = db.functions().iter().find(|function| function.id == id);
        function.expect("a function").name.clone()
    };
    edges
        .map(|edge| {
            let callee = match edge.callee {
                CallGraphCallee::Function(id) => name(id),
                callee => format!("{callee:?}"),
            };
            (
                format!("{}:{}", name(edge.caller), edge.span.start_col),
                callee,
                edge.precision,
                edge.algorithm,
                edge.correction.map(str::to_string),
            )
        })
        .collect()
}

fn edges(db: &AnalysisDb) -> Vec<Row> {
    rows(db, CallGraph::build(db).edges())
}

fn engine_edges(db: &AnalysisDb) -> Vec<Row> {
    rows(db, CallGraph::build(db).engine_edges())
}

fn targets(db: &AnalysisDb, caller: &str) -> Vec<Row> {
    let mut rows = edges(db);
    rows.retain(|row| row.0.starts_with(&format!("{caller}:")));
    rows
}

fn outcomes(db: &AnalysisDb) -> Vec<(State, Option<&'static str>)> {
    let report = db.corrections_report().expect("a report");
    report
        .files
        .iter()
        .flat_map(|file| &file.installs)
        .flat_map(|install| &install.outcomes)
        .map(|outcome| (outcome.state, outcome.reason))
        .collect()
}

fn found(db: &AnalysisDb, name: &str) -> Vec<String> {
    let events = crate::policy_queries::matching_events(db, EventPattern::call(name));
    let mut found = events
        .iter()
        .map(|event| format!("{}:{}", event.file(), event.range().start_line))
        .collect::<Vec<_>>();
    found.dedup();
    found
}

fn reached(db: &AnalysisDb, target: &str, minimum: PolicyPrecision) -> usize {
    let mut query = ReachQuery::new(EventPattern::call(target));
    query.minimum_precision = minimum;
    crate::policy_queries::forbidden_reachable(db, query).len()
}

#[test]
fn an_added_edge_is_conservative_and_names_its_file() {
    let repo = Repo::new();
    let engine = edges(&repo.analyse());
    assert_eq!(targets(&repo.analyse(), "open"), []);
    repo.review(vec![repo.edge(OPEN, "save")], Vec::new());
    let db = repo.analyse();
    let expected = (
        "open:37".to_string(),
        "save".to_string(),
        CallEdgePrecision::Conservative,
        CallEdgeAlgorithm::Reviewed,
        Some(".polint/corrections/review.json".to_string()),
    );
    assert_eq!(targets(&db, "open"), [expected]);
    assert_eq!(edges(&db).len(), engine.len() + 1);
    assert_eq!(engine_edges(&db), engine);
    assert_eq!(outcomes(&db), [(State::Applied, None)]);
}

#[test]
fn a_rejected_edge_is_gone_from_every_answer_but_the_engines() {
    let repo = Repo::new();
    let before = repo.analyse();
    let engine = edges(&before);
    for (caller, call) in [("direct", DIRECT), ("member", MEMBER)] {
        assert_eq!(targets(&before, caller).len(), 1);
        repo.review(Vec::new(), vec![repo.edge(call, "save")]);
        let db = repo.analyse();
        assert_eq!(outcomes(&db), [(State::Applied, None)]);
        assert_eq!(targets(&db, caller), [], "{caller}");
        assert_eq!(engine_edges(&db), engine);
        let line = DEP
            .lines()
            .position(|line| line.contains(&format!("function {caller}(")))
            .expect("the caller")
            + 1;
        let at = format!("node_modules/dep/index.js:{line}");
        assert!(found(&before, "save").contains(&at), "{caller} before");
        assert!(!found(&db, "save").contains(&at), "{caller} after");
        std::fs::remove_file(repo.0.path().join(".polint/corrections/review.json"))
            .expect("remove the file");
    }
}

#[test]
fn a_rejection_keeps_the_other_targets() {
    let repo = Repo::new();
    let names = |db: &AnalysisDb| {
        let mut names = targets(db, "run")
            .into_iter()
            .map(|row| row.1)
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    assert_eq!(names(&repo.analyse()), ["load", "save"]);
    repo.review(Vec::new(), vec![repo.edge(RUN, "save")]);
    assert_eq!(names(&repo.analyse()), ["load"]);
}

/// The engine also names an imported function by the symbol of the import.
#[test]
fn a_rejected_import_is_gone_by_its_symbol_too() {
    for (main, call) in [
        (
            "import { save } from './save.mjs';\nexport function run(value) { return save(value); }\n",
            "save(value)",
        ),
        (
            "import { save as keep } from './save.mjs';\nexport function run(value) { return keep(value); }\n",
            "keep(value)",
        ),
        (
            "import save from './save.mjs';\nexport function run(value) { return save(value); }\n",
            "save(value)",
        ),
        (
            "const { save } = require('./save.mjs');\nexports.run = function run(value) { return save(value); };\n",
            "save(value)",
        ),
        (
            "const lib = require('./save.mjs');\nexports.run = function run(value) { return lib.save(value); };\n",
            "lib.save(value)",
        ),
    ] {
        let repo = Repo::new();
        repo.write(
            "src/main.js",
            "import { run } from 'dep';\nrun(process.argv[2]);\n",
        );
        repo.install("node_modules/dep", "1.0.0", main);
        repo.write(
            "node_modules/dep/save.mjs",
            "export function save(value) { return value; }\nexport default save;\n",
        );
        let before = targets(&repo.analyse(), "run");
        assert!(
            before.iter().any(|row| row.1 == "save"),
            "{main}: {before:?}"
        );
        repo.review(Vec::new(), vec![repo.edge(("run", call), "save")]);
        let db = repo.analyse();
        assert_eq!(targets(&db, "run"), [], "{main}");
        let at = "node_modules/dep/index.js:2".to_string();
        assert!(!found(&db, "save").contains(&at), "{main}");
    }
}

/// Two classes with a method of one name: rejecting one leaves the other, also
/// for a query by the name written at the call.
#[test]
fn a_rejection_keeps_another_target_of_the_same_name() {
    let source = "\
class One { save() { return 1; } }
class Two { save() { return 2; } }
function run(first) { const item = first ? new One() : new Two(); return item.save(); }
module.exports = { run };
";
    let repo = Repo::new();
    repo.install("node_modules/dep", "1.0.0", source);
    repo.write("src/main.js", "require('dep').run(process.argv[2]);\n");
    let before = repo.analyse();
    assert_eq!(
        targets(&before, "run").len(),
        4,
        "{:?}",
        targets(&before, "run")
    );
    repo.review(
        Vec::new(),
        vec![repo.edge(("run", "item.save()"), "One.save")],
    );
    let db = repo.analyse();
    let left = targets(&db, "run");
    assert!(left.iter().any(|row| row.1 == "Two.save"), "{left:?}");
    assert!(!left.iter().any(|row| row.1 == "One.save"), "{left:?}");
    assert_eq!(found(&db, "save"), found(&before, "save"));
}

#[test]
fn a_walk_goes_on_from_an_added_edge_at_its_precision() {
    let repo = Repo::new();
    let corrected = |rejected| {
        repo.review(vec![repo.edge(OPEN, "save")], rejected);
        repo.analyse()
    };
    std::fs::write(
        repo.0.path().join("src/main.js"),
        "import dep from 'dep';\nexport function entry() { return dep.open('save', 1); }\n",
    )
    .expect("write the app");
    assert_eq!(
        reached(&repo.analyse(), "write", PolicyPrecision::Conservative),
        0
    );
    let db = corrected(Vec::new());
    assert_ne!(reached(&db, "write", PolicyPrecision::Conservative), 0);
    assert_eq!(reached(&db, "write", PolicyPrecision::Exact), 0);
    let db = corrected(vec![repo.edge(("save", "write(value)"), "write")]);
    assert_eq!(reached(&db, "write", PolicyPrecision::Conservative), 0);
}

#[test]
fn a_corrected_call_is_reported_as_unknown() {
    let repo = Repo::new();
    let corrected = |db: &AnalysisDb| {
        crate::analysis::unknown_taxonomy::collect::public_capability_unknowns(db, "calls", &[])
            .iter()
            .filter(|row| row.reason.as_deref() == Some("changed_by_a_correction"))
            .count()
    };
    assert_eq!(corrected(&repo.analyse()), 0);
    repo.review(Vec::new(), vec![repo.edge(DIRECT, "save")]);
    assert_eq!(corrected(&repo.analyse()), 1);
    repo.review(vec![repo.edge(DIRECT, "load")], Vec::new());
    assert_eq!(corrected(&repo.analyse()), 1);
}

#[test]
fn no_flow_answer_is_complete_through_a_corrected_call() {
    let repo = Repo::new();
    std::fs::write(
        repo.0.path().join("src/main.js"),
        "const dep = require('dep');\nfunction input() { return 'x'; }\nfunction sink(value) { return 1; }\nsink(dep.direct(input()));\n",
    )
    .expect("write the app");
    let ask = |db: &AnalysisDb| -> FlowAnswer {
        let spec = FlowSpec::new()
            .source(FlowSource::call_result("input"))
            .sink(FlowSink::call_argument("sink", 0));
        crate::flow_queries::flows(db, &spec)
    };
    let changed = |answer: &FlowAnswer| {
        answer.unknowns.iter().any(|unknown| {
            matches!(unknown, FlowUnknown::UntrackedValue { construct, line: 6, .. }
                if construct == "a call changed by a correction")
        })
    };
    assert!(!changed(&ask(&repo.analyse())));
    let save = || repo.edge(DIRECT, "save");
    let load = || repo.edge(DIRECT, "load");
    for (added, rejected) in [
        (vec![load()], Vec::new()),
        (Vec::new(), vec![save()]),
        (vec![load()], vec![save()]),
    ] {
        repo.review(added, rejected);
        let answer = ask(&repo.analyse());
        assert!(changed(&answer), "{:?}", answer.unknowns);
        assert!(!answer.is_complete());
    }
}

#[test]
fn a_rejected_call_is_no_sink_by_its_written_name() {
    let repo = Repo::new();
    let source = DEP.replace(
        "function member(value) { return table.save(value); }",
        "function input() { return 'x'; }\nfunction member() { return table.save(input()); }",
    );
    repo.install("node_modules/dep", "1.0.0", &source);
    repo.write("src/main.js", "require('dep').member();\n");
    let flows = |db: &AnalysisDb| {
        let spec = FlowSpec::new()
            .source(FlowSource::call_result("input"))
            .sink(FlowSink::call("save"));
        crate::flow_queries::flows(db, &spec).flows.len()
    };
    assert_eq!(flows(&repo.analyse()), 1);
    let call = ("member", "table.save(input())");
    repo.review(Vec::new(), vec![repo.edge(call, "save")]);
    assert_eq!(flows(&repo.analyse()), 0);
}

/// Flows read more names of library calls than the call graph shows. A correction
/// works the same beside them: with and without a rule that asks for flows, where the
/// run may use stored graphs of packages, and from a warm cache.
#[test]
fn corrections_stand_beside_the_library_names_flows_read() {
    let repo = Repo::new();
    let source = "\
const { createClient } = require('@oaiz/sdk');
const client = createClient({});
function input() { return 'x'; }
function save(value) { return client.from('notes').select('text').insert(value); }
function load(value) { return value; }
function direct(value) { return save(value); }
module.exports = { go() { return direct(input()); } };
";
    repo.install("node_modules/dep", "1.0.0", source);
    repo.write("src/main.js", "require('dep').go();\n");
    let flows = |db: &AnalysisDb| {
        let spec = FlowSpec::new()
            .source(FlowSource::call_result("input"))
            .sink(FlowSink::model("oaiz_write"));
        let answer = crate::flow_queries::flows(db, &spec);
        (answer.flows.len(), answer.is_complete())
    };
    let said = |db: &AnalysisDb| {
        let report = db.corrections_report();
        let said = report
            .map(|report| report.diagnostics())
            .unwrap_or_default();
        said.into_iter().map(|it| it.message).collect::<Vec<_>>()
    };
    let calls = ["call_graph"];
    let both = ["call_graph", "dataflow"];
    let edge = |target| repo.edge(DIRECT, target);
    let (save, load) = (edge("save"), edge("load"));
    for stored in [false, true] {
        repo.write(
            ".polint.toml",
            &format!("[languages.ts]\npackage_graphs = {stored}\nentries = [\"src/main.js\"]\nloader = \"node\"\n"),
        );
        let _ = std::fs::remove_dir_all(repo.0.path().join(".polint/corrections"));
        let kept = tempfile::tempdir().expect("tempdir");
        let cache = Cache::new(kept.path(), true);
        let engine = edges(&repo.analyse_for(&calls, &cache));
        assert_eq!(edges(&repo.analyse_for(&both, &cache)), engine);
        assert_eq!(flows(&repo.analyse_for(&both, &cache)).0, 1);
        for (added, rejected, found) in [
            (Vec::new(), vec![save.clone()], 0),
            (vec![load.clone()], Vec::new(), 1),
        ] {
            repo.review(added, rejected);
            let beside = repo.analyse_for(&both, &cache);
            let alone = repo.analyse_for(&calls, &cache);
            assert_eq!(outcomes(&beside), [(State::Applied, None)], "{stored}");
            assert_eq!(outcomes(&alone), outcomes(&beside));
            assert_eq!(said(&alone), said(&beside));
            assert_eq!(edges(&alone), edges(&beside));
            assert_ne!(edges(&beside), engine);
            assert_eq!(engine_edges(&beside), engine);
            assert_eq!(flows(&beside), (found, false), "{stored}");
        }
    }
}

/// One of two targets is rejected at a call that is written with its name.
#[test]
fn flows_follow_the_target_that_is_left_and_not_the_rejected_name() {
    let functions = "\
function input() { return 'x'; }
function save(value) { return value; }
function load(value) { return value; }
";
    let flows = |db: &AnalysisDb, source: &str, sink: &str| {
        let spec = FlowSpec::new()
            .source(FlowSource::call_result(source))
            .sink(FlowSink::call(sink));
        crate::flow_queries::flows(db, &spec).flows.len()
    };
    let repo = Repo::new();
    repo.write("src/main.js", "require('dep').run();\n");

    // As a sink.
    let sinks = format!(
        "{functions}const db = {{ save: process.argv[2] ? save : load }};\nfunction run() {{ return db.save(input()); }}\nmodule.exports = {{ run }};\n"
    );
    repo.install("node_modules/dep", "1.0.0", &sinks);
    let both = |db: &AnalysisDb| (flows(db, "input", "save"), flows(db, "input", "load"));
    assert_eq!(both(&repo.analyse()), (1, 1));
    let call = ("run", "db.save(input())");
    repo.review(Vec::new(), vec![repo.edge(call, "save")]);
    assert_eq!(both(&repo.analyse()), (0, 1), "save is rejected");
    std::fs::remove_dir_all(repo.0.path().join(".polint/corrections")).expect("remove");
    repo.review(Vec::new(), vec![repo.edge(call, "load")]);
    assert_eq!(both(&repo.analyse()), (1, 0), "load is rejected");
    std::fs::remove_dir_all(repo.0.path().join(".polint/corrections")).expect("remove");

    // As a source, with and without another target.
    for (db, call, before) in [
        (
            "const db = { input: process.argv[2] ? input : load };\nfunction run() { return save(db.input()); }",
            "db.input()",
            1,
        ),
        ("function run() { return save(input()); }", "input()", 1),
    ] {
        repo.install(
            "node_modules/dep",
            "1.0.0",
            &format!("{functions}{db}\nmodule.exports = {{ run }};\n"),
        );
        assert_eq!(flows(&repo.analyse(), "input", "save"), before, "{call}");
        repo.review(Vec::new(), vec![repo.edge(("run", call), "input")]);
        assert_eq!(flows(&repo.analyse(), "input", "save"), 0, "{call}");
        std::fs::remove_dir_all(repo.0.path().join(".polint/corrections")).expect("remove");
    }
}

/// Older evidence that says the same as evidence for the installed version adds
/// nothing: not its file, and not its kind of call.
#[test]
fn current_evidence_replaces_older_evidence_that_agrees() {
    let repo = Repo::new();
    let mut older = repo.edge(EACH, "load");
    older.evidence = None;
    repo.correct("a-run", &repo.file(recording(), vec![older], Vec::new()));
    repo.install("node_modules/dep", "1.0.1", DEP);
    let mut current = repo.edge(EACH, "load");
    current.kind = Some(EdgeKind::Callback);
    repo.review(vec![current], Vec::new());
    let db = repo.analyse();
    let newer = Some("newer evidence for this version");
    assert_eq!(
        outcomes(&db),
        [(State::OutOfDate, newer), (State::Applied, None)]
    );
    let corrected = db
        .refined_call_edges()
        .iter()
        .filter_map(|row| Some((row.correction()?, row.is_scheduled_callback())))
        .collect::<Vec<_>>();
    assert_eq!(corrected, [(".polint/corrections/review.json", true)]);
}

#[test]
fn a_recorded_callback_is_not_a_direct_call() {
    let repo = Repo::new();
    let mut edge = repo.edge(EACH, "load");
    edge.kind = Some(EdgeKind::Callback);
    edge.evidence = None;
    repo.correct("run", &repo.file(recording(), vec![edge], Vec::new()));
    let db = repo.analyse();
    assert_eq!(outcomes(&db), [(State::Applied, None)]);
    let row = db
        .refined_call_edges()
        .iter()
        .find(|row| row.algorithm == CallAlgorithm::Recorded)
        .expect("the callback");
    assert!(row.is_scheduled_callback());
    assert!(row.has_remapped_arguments());
}

#[test]
fn an_edge_the_engine_has_changes_nothing() {
    let repo = Repo::new();
    let engine = edges(&repo.analyse());
    repo.review(
        vec![repo.edge(DIRECT, "save"), repo.edge(RUN, "load")],
        vec![repo.edge(DIRECT, "load")],
    );
    let db = repo.analyse();
    let absent = Some("the engine does not find this call");
    assert_eq!(
        outcomes(&db),
        [
            (State::AlreadyFound, None),
            (State::AlreadyFound, None),
            (State::AlreadyFound, absent)
        ]
    );
    assert_eq!(edges(&db), engine);
    assert!(db.corrected_calls().is_none());
}

#[test]
fn a_correction_carries_to_a_release_that_leaves_its_code_alone() {
    let repo = Repo::new();
    repo.review(vec![repo.edge(OPEN, "save")], vec![repo.edge(RUN, "load")]);
    let applied = [(State::Applied, None), (State::Applied, None)];
    let prefixed = format!("// A new header.\n{DEP}");
    // Same code, other version.
    repo.install("node_modules/dep", "1.1.0", DEP);
    let db = repo.analyse();
    assert_eq!(outcomes(&db), applied);
    let install = &db.corrections_report().expect("a report").files[0].installs[0];
    assert!(install.digest_matches && !install.current);
    // The top level around the calls changed: only the addition carries.
    repo.install("node_modules/dep", "1.1.0", &prefixed);
    let around = (State::OutOfDate, Some("code around the call changed"));
    assert_eq!(outcomes(&repo.analyse()), [applied[0], around]);
    // The target of both changed.
    let edited = DEP
        .replace("return write(value);", "return write(value + 1);")
        .replace(
            "function load(value) { return value; }",
            "function load(value) { return 0; }",
        );
    repo.install("node_modules/dep", "1.1.0", &edited);
    let changed = (State::OutOfDate, Some("function changed"));
    assert_eq!(outcomes(&repo.analyse()), [changed, changed]);
}

#[test]
fn a_binding_that_now_points_elsewhere_ends_a_rejection() {
    let source = |target: &str| {
        format!(
            "function a() {{ return 1; }}\nfunction b() {{ return 2; }}\nconst pick = {target};\nfunction run() {{ return pick(); }}\nmodule.exports = {{ run, a, b }};\n"
        )
    };
    let repo = Repo::new();
    repo.write("src/main.js", "require('dep').run();\n");
    repo.install("node_modules/dep", "1.0.0", &source("a"));
    repo.review(Vec::new(), vec![repo.edge(("run", "pick()"), "b")]);
    assert_eq!(outcomes(&repo.analyse())[0].0, State::AlreadyFound);
    repo.install("node_modules/dep", "2.0.0", &source("b"));
    let db = repo.analyse();
    assert_eq!(
        outcomes(&db),
        [(State::OutOfDate, Some("code around the call changed"))]
    );
    assert_eq!(targets(&db, "run")[0].1, "b");
}

#[test]
fn each_installed_copy_is_matched_apart() {
    let repo = Repo::new();
    let second = "node_modules/outer/node_modules/dep";
    repo.write(
        "node_modules/outer/package.json",
        r#"{"name":"outer","version":"1.0.0","main":"index.js"}"#,
    );
    repo.write(
        "node_modules/outer/index.js",
        "module.exports = require('dep');\n",
    );
    repo.install(
        second,
        "0.9.0",
        &DEP.replace("globalThis[name](value)", "eval(name)(value)"),
    );
    repo.write(
        "src/main.js",
        "require('dep').open('save', 1);\nrequire('outer').open('save', 1);\n",
    );
    repo.review(vec![repo.edge(OPEN, "save")], Vec::new());
    let db = repo.analyse();
    let report = db.corrections_report().expect("a report");
    let copies = report.files[0]
        .installs
        .iter()
        .map(|install| {
            (
                install.root.as_str(),
                install.current,
                install.outcomes[0].state,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        copies,
        [
            ("node_modules/dep", true, State::Applied),
            (second, false, State::OutOfDate)
        ]
    );
}

#[test]
fn the_solver_never_sees_a_correction() {
    let repo = Repo::new();
    let constraints = |db: &AnalysisDb| {
        let mut texts = db
            .solver_derived_edges()
            .iter()
            .map(|edge| db.resolve_stable_key(edge.stable_key).to_string())
            .collect::<Vec<_>>();
        texts.sort();
        texts
    };
    let before = constraints(&repo.analyse());
    repo.review(
        vec![repo.edge(OPEN, "save")],
        vec![repo.edge(DIRECT, "save")],
    );
    let db = repo.analyse();
    assert_eq!(outcomes(&db).len(), 2);
    assert_eq!(constraints(&db), before);
}

#[test]
fn a_package_outside_the_check_has_no_outcome() {
    let repo = Repo::new();
    let mut file = repo.file(review(), vec![repo.edge(OPEN, "save")], Vec::new());
    file.package.name = "elsewhere".to_string();
    repo.correct("review", &file);
    let db = repo.analyse();
    let report = db.corrections_report().expect("a report");
    assert!(report.files[0].installs.is_empty());
    assert!(!report.has_problem());
    assert_eq!(report.diagnostics().len(), 1);
    assert!(report.human().contains("not in this check"));
}

#[test]
fn files_of_a_directory_without_an_analysed_package_still_load() {
    let repo = Repo::new();
    repo.write(".polint/corrections/broken.json", "{");
    let loaded = load_files(repo.0.path());
    assert_eq!(loaded.files.len(), 1);
    let db = repo.analyse();
    let report = db.corrections_report().expect("a report");
    assert!(report.has_problem());
    assert!(report.human().contains("not used"));
}

/// Every outcome of up to three pieces of evidence for one edge, in every order.
#[test]
fn conflicts_are_solved_as_sets() {
    let piece = |file: usize, added: bool, recording: bool, current: bool| Candidate {
        file,
        edge: 0,
        install: 0,
        added,
        kind: EdgeKind::Call,
        current,
        recording,
    };
    const NEWER: &str = "newer evidence for this version";
    const DISAGREE: &str = "two reviews disagree";
    const SAW: &str = "a recording saw this call";
    const PROVES: &str = "the engine proves this call";
    let run = |file| piece(file, true, true, true);
    let add = |file| piece(file, true, false, true);
    let reject = |file| piece(file, false, false, true);
    let old = |mut candidate: Candidate| {
        candidate.current = false;
        candidate
    };
    let conservative = Some(CallPrecision::Conservative);
    let exact = Some(CallPrecision::Exact);
    let applied = "applied";
    let already = "already found";
    let cases: Vec<(Vec<Candidate>, Option<CallPrecision>, Vec<&str>)> = vec![
        (vec![add(0), add(1)], None, vec![applied, applied]),
        (vec![run(0), add(1)], None, vec![applied, applied]),
        (vec![run(0), add(1)], conservative, vec![already, already]),
        (vec![add(0)], Some(CallPrecision::Heuristic), vec![applied]),
        (vec![reject(0), reject(1)], exact, vec![applied, applied]),
        (
            vec![reject(0)],
            Some(CallPrecision::Heuristic),
            vec![applied],
        ),
        (vec![add(0), reject(1)], None, vec![DISAGREE, DISAGREE]),
        (vec![run(0), reject(1)], None, vec![applied, SAW]),
        (
            vec![run(0), add(1), reject(2)],
            None,
            vec![applied, applied, SAW],
        ),
        (vec![old(run(0)), reject(1)], exact, vec![NEWER, applied]),
        (vec![old(reject(0)), add(1)], None, vec![NEWER, applied]),
        (vec![old(add(0)), add(1)], None, vec![NEWER, applied]),
        (
            vec![old(run(0)), add(1)],
            conservative,
            vec![NEWER, already],
        ),
        (vec![old(reject(0)), reject(1)], exact, vec![NEWER, applied]),
        (
            vec![old(add(0)), add(1), reject(2)],
            None,
            vec![NEWER, DISAGREE, DISAGREE],
        ),
        (vec![old(reject(0))], exact, vec![PROVES]),
        (
            vec![old(reject(0)), old(add(1))],
            exact,
            vec![PROVES, already],
        ),
        (vec![old(reject(0))], conservative, vec![applied]),
    ];
    for (candidates, engine, expected) in cases {
        let count = candidates.len();
        for start in 0..count {
            for back in [false, true] {
                let mut order = (0..count)
                    .map(|at| (start + at) % count)
                    .collect::<Vec<_>>();
                if back {
                    order.reverse();
                }
                let turned = order.iter().map(|at| candidates[*at]).collect::<Vec<_>>();
                let got = decide(&turned, engine);
                for (at, outcome) in order.iter().zip(got) {
                    let said = match outcome.state {
                        State::Applied => applied,
                        State::AlreadyFound => already,
                        _ => outcome.reason.expect("a reason"),
                    };
                    assert_eq!(said, expected[*at], "{candidates:?} {engine:?}");
                }
            }
        }
    }
}

/// Code above a function, or in a function nested in it, can change.
#[test]
fn an_anchor_follows_the_text_of_its_own_code_only() {
    let source = "\
const greeting = 'h\u{e9}llo \u{1f680}';
function unrelated() { return 1; }
const handlers = [() => 1, () => 1];
const Named = class {
  dispatch(name) {
    function inner() { return 1; }
    globalThis[name]();
    globalThis[name]();
    return inner;
  }
};
module.exports = { handlers, Named, greeting, unrelated };
";
    let repo = Repo::new();
    repo.write(
        "src/main.js",
        "new (require('dep').Named)().dispatch('x');\n",
    );
    repo.install("node_modules/dep", "1.0.0", source);
    let edge = repo.edge(("Named.dispatch", "globalThis[name]()"), "unrelated");
    assert_eq!((edge.call.copy, edge.call.of), (1, 2));
    let mut second = edge.clone();
    second.call.copy = 2;
    let arrow = repo.edge(
        ("Named.dispatch", "globalThis[name]()"),
        "<polint:anonymous>",
    );
    assert_eq!((arrow.target.copy, arrow.target.of), (1, 2));
    repo.review(vec![edge, second, arrow], Vec::new());
    let states = |source: &str| {
        repo.install("node_modules/dep", "1.0.1", source);
        outcomes(&repo.analyse())
    };
    let applied = (State::Applied, None);
    let copies = (State::OutOfDate, Some("number of copies changed"));
    let changed = (State::OutOfDate, Some("function changed"));
    assert_eq!(states(source), [applied; 3]);
    assert_eq!(states(&format!("// A header.\n{source}")), [applied; 3]);
    assert_eq!(
        states(&source.replace("inner() { return 1; }", "inner() { return 9; }")),
        [applied; 3]
    );
    assert_eq!(
        states(&source.replace("[() => 1, () => 1]", "[() => 1, () => 1, () => 1]")),
        [applied, applied, copies]
    );
    assert_eq!(
        states(&source.replace("unrelated() { return 1; }", "unrelated() { return 2; }")),
        [changed, changed, applied]
    );
    assert_eq!(
        states(&source.replacen("    globalThis[name]();\n", "", 1)),
        [changed; 3]
    );
}
