use std::path::{Path, PathBuf};

use super::{TsPackageGraph, export, restore_base_constraints};
use crate::analysis_kernel::{AnalysisKernel, KernelInput, PackageKernelOutput};
use crate::analysis_neutral::package_graph::ConstraintEntry;
use crate::analysis_neutral::semantic_graph::constraints::ConstraintKind;
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::ts::constraints::TsValueFlows;

const REFINED: &[&str] = &[
    "syntax",
    "calls",
    "control_flow",
    "dataflow",
    "call_graph",
    "symbols",
    "references",
];

/// A package of three modules joined by a re-exporting barrel.
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/js-analysis-bench/constructs/esm-reexport/named-barrel")
}

fn stage(into: &Path) {
    std::fs::create_dir_all(into).expect("create staged directory");
    for entry in std::fs::read_dir(fixture()).expect("read fixture directory") {
        let entry = entry.expect("fixture entry").path();
        if entry.is_file() {
            let name = entry.file_name().expect("entry name");
            std::fs::copy(&entry, into.join(name)).expect("copy fixture file");
        }
    }
}

fn run(root: &Path, parallel: bool) -> PackageKernelOutput {
    let loaded = load_config(root).expect("default config loads");
    let plan = AnalysisPlan::from_capability_names_for_test(REFINED);
    AnalysisKernel::run_for_package_graph(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: "config",
        rule_digest: "rules",
        plan: &plan,
        parallel,
    })
    .expect("kernel should run")
}

/// The serialized package graph of the package staged at `root`, analysed
/// on a pool of `threads` threads.
fn exported(root: &Path, threads: usize) -> String {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .expect("thread pool builds");
    pool.install(|| {
        let pkg = run(root, threads > 1);
        let capture = pkg.ts_capture.expect("TS value-flow capture");
        let graph = export(&pkg.output.db, capture, root, None).expect("package graph exports");
        serde_json::to_string_pretty(&graph).expect("package graph serializes")
    })
}

#[test]
fn the_graph_does_not_depend_on_the_thread_count() {
    let dir = tempfile::tempdir().expect("temp dir");
    stage(dir.path());
    let one = exported(dir.path(), 1);
    let eight = exported(dir.path(), 8);
    assert!(one.contains("\"sites\""), "the graph holds its answers");
    assert_eq!(one, eight);
}

#[test]
fn the_graph_does_not_depend_on_where_the_package_is_checked_out() {
    let first = tempfile::tempdir().expect("temp dir");
    let second = tempfile::tempdir().expect("temp dir");
    let moved = second.path().join("deeper").join("checkout");
    stage(first.path());
    stage(&moved);
    assert_eq!(exported(first.path(), 1), exported(&moved, 1));

    // Also verify moved-checkout determinism for the TsBoundary payload
    // (per-file flows, local request paths, surviving and displaced base constraints).
    let factories_a = tempfile::tempdir().expect("temp dir");
    let factories_b = tempfile::tempdir().expect("temp dir");
    let moved_factories = factories_b.path().join("nested").join("dir");
    stage_factories(factories_a.path());
    stage_factories(&moved_factories);
    let json_a = exported(factories_a.path(), 1);
    let json_b = exported(&moved_factories, 1);
    assert_eq!(json_a, json_b);
    let parsed: TsPackageGraph = serde_json::from_str(&json_a).expect("parse graph");
    assert!(
        !parsed.boundary.language.files.is_empty()
            && !parsed.boundary.language.base.surviving.is_empty()
            && !parsed.boundary.language.base.displaced.is_empty(),
        "factory graph must carry non-empty TsBoundary payload"
    );
    assert!(
        !json_a.contains(factories_a.path().to_string_lossy().as_ref())
            && !json_b.contains(moved_factories.to_string_lossy().as_ref()),
        "serialized TsBoundary must not leak checkout paths"
    );
}

#[test]
fn the_graph_names_no_run_local_id() {
    let dir = tempfile::tempdir().expect("temp dir");
    stage(dir.path());
    let graph = exported(dir.path(), 1);
    for id in [
        "FileId",
        "FunctionId",
        "CallSiteId",
        "SemanticNodeId",
        "SymbolId",
        "ObjectTokenId",
        "PtVarId",
        "TypeFactId",
        "StableKeyId",
    ] {
        assert!(!graph.contains(id), "the graph names a {id}");
    }
    let root = dir.path().to_string_lossy();
    assert!(
        !graph.contains(root.as_ref()),
        "the graph names its checkout"
    );
}

#[test]
fn the_graph_answers_every_call_site_it_holds() {
    let dir = tempfile::tempdir().expect("temp dir");
    stage(dir.path());
    let pkg = run(dir.path(), false);
    let capture = pkg.ts_capture.expect("TS value-flow capture");
    let graph = export(&pkg.output.db, capture, dir.path(), None).expect("package graph exports");
    assert!(!graph.functions.is_empty());
    assert!(!graph.constraints.is_empty());
    let sites = graph
        .sites
        .iter()
        .map(|site| site.callsite)
        .collect::<Vec<_>>();
    let callsites = graph
        .callsites
        .iter()
        .map(|site| site.node)
        .collect::<Vec<_>>();
    assert_eq!(sites, callsites);
    let count = u32::try_from(graph.nodes.len()).expect("node count fits u32");
    for site in &graph.sites {
        assert!(site.targets.iter().all(|target| *target < count));
    }
}

/// Eight factories, one per file, each returning an object whose methods come
/// from a prototype module. The calls in `main.js` reach those methods only
/// through the summary of what each factory returns.
fn stage_factories(into: &Path) {
    std::fs::create_dir_all(into).expect("create staged directory");
    std::fs::write(
        into.join("package.json"),
        r#"{"name":"factories","main":"main.js"}"#,
    )
    .expect("write package.json");
    let mut main = String::new();
    for i in 0..8 {
        std::fs::write(
            into.join(format!("proto{i}.js")),
            format!("exports.handle{i} = function handle{i}() {{ return {i}; }};\n"),
        )
        .expect("write prototype");
        std::fs::write(
            into.join(format!("factory{i}.js")),
            format!(
                "var proto = require(\"./proto{i}\");\n\
                 module.exports = function make{i}() {{\n  var app = {{}};\n  \
                 Object.assign(app, proto);\n  return app;\n}};\n"
            ),
        )
        .expect("write factory");
        main.push_str(&format!(
            "var make{i} = require(\"./factory{i}\");\nvar app{i} = make{i}();\napp{i}.handle{i}();\n"
        ));
    }
    std::fs::write(into.join("main.js"), main).expect("write main.js");
}

/// The functions `main.js` calls in the package graph exported from `root`
/// on `threads` threads, as `(name, file)` pairs, with the graph itself.
fn targets_called_from_main(root: &Path, threads: usize) -> (Vec<(String, String)>, String) {
    let text = exported(root, threads);
    let graph: serde_json::Value = serde_json::from_str(&text).expect("graph parses");
    let function = |node: &serde_json::Value| {
        graph["functions"]
            .as_array()
            .expect("functions")
            .iter()
            .find(|function| &function["node"] == node)
            .map(|function| {
                (
                    function["name"].as_str().expect("name").to_string(),
                    function["identity"]["path"]
                        .as_str()
                        .expect("path")
                        .to_string(),
                )
            })
            .expect("target is a function of the graph")
    };
    let mut targets = Vec::new();
    for site in graph["sites"].as_array().expect("sites") {
        let callsite = graph["callsites"]
            .as_array()
            .expect("callsites")
            .iter()
            .find(|callsite| callsite["node"] == site["callsite"])
            .expect("site names a callsite");
        if function(&callsite["caller"]).1 != "main.js" {
            continue;
        }
        for target in site["targets"].as_array().expect("targets") {
            targets.push(function(target));
        }
    }
    targets.sort();
    (targets, text)
}

#[test]
fn return_summaries_across_files_do_not_depend_on_the_thread_count() {
    let dir = tempfile::tempdir().expect("temp dir");
    stage_factories(dir.path());
    let (one, one_graph) = targets_called_from_main(dir.path(), 1);
    let handlers = one
        .iter()
        .filter(|(name, _)| name.starts_with("handle"))
        .cloned()
        .collect::<Vec<_>>();
    let expected = (0..8)
        .map(|i| (format!("handle{i}"), format!("proto{i}.js")))
        .collect::<Vec<_>>();
    assert_eq!(
        handlers, expected,
        "each call reaches the method its factory returns"
    );
    let (eight, eight_graph) = targets_called_from_main(dir.path(), 8);
    assert_eq!(one, eight);
    assert_eq!(one_graph, eight_graph);
}

#[test]
fn base_constraints_restore_matches_captured_pre_projection_set() {
    let dir = tempfile::tempdir().expect("temp dir");
    stage_factories(dir.path());
    let pkg = run(dir.path(), false);
    let db = &pkg.output.db;
    let capture = pkg.ts_capture.expect("TS value-flow capture");
    let surviving_base = capture.surviving_base.clone();
    let displaced_base = capture.displaced_base.clone();
    let node_keys = capture.node_keys.clone();
    let graph = export(db, capture, dir.path(), None).expect("export");

    // Reconstruct the actual pre-projection set directly from capture's surviving + displaced rows.
    let interner = db.stable_key_interner();
    let node_number = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(i, text)| (text.as_str(), i as u32))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut expected = surviving_base
        .iter()
        .chain(displaced_base.iter())
        .filter(|c| !matches!(c.kind, ConstraintKind::TypeConstraint { .. }))
        .map(|c| {
            let mut kind = c.kind.clone();
            kind.remap_nodes(|id| {
                let text = interner.resolve(node_keys[id.0 as usize]);
                crate::analysis_neutral::ids::SemanticNodeId(u64::from(node_number[text.as_ref()]))
            });
            ConstraintEntry {
                kind,
                status: c.status,
                precision: c.precision,
                key: interner.resolve(c.stable_key).to_string(),
            }
        })
        .collect::<Vec<_>>();
    expected.sort();
    expected.dedup();

    let restored = restore_base_constraints(&graph).expect("restore base");
    assert_eq!(restored, expected);
    assert!(
        !graph.boundary.language.base.displaced.is_empty(),
        "factory fixture must displace some base constraints"
    );
    assert!(
        !graph.boundary.language.base.surviving.is_empty(),
        "factory fixture must retain some surviving base constraints"
    );
}

#[test]
fn boundary_round_trips_spread_bind_and_rejects_duplicate_map_keys() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(
        dir.path().join("package.json"),
        r#"{"name":"spreadbind","version":"1.0.0","type":"module"}"#,
    )
    .expect("write package.json");
    std::fs::write(
        dir.path().join("index.js"),
        "\
function target(a, b, c) { return a(b, c); }
const bound = target.bind(null, function first() {});
const tail = [1, 2];
export function run() { return bound(...tail); }
",
    )
    .expect("write index.js");
    let pkg = run(dir.path(), false);
    let capture = pkg.ts_capture.expect("capture");
    let graph = export(&pkg.output.db, capture, dir.path(), None).expect("export");
    let text = serde_json::to_string(&graph).expect("serialize");
    let restored: TsPackageGraph = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(restored, graph);
    assert_eq!(
        restored.identity.schema,
        crate::analysis_neutral::package_graph::PACKAGE_GRAPH_SCHEMA
    );

    // Duplicate keys in sorted pair maps must be rejected on deserialization.
    let mut value = serde_json::to_value(TsValueFlows::default()).expect("value");
    value["copied_functions"] = serde_json::json!([[[1, 2], [3, 4]], [[1, 2], [5, 6]]]);
    let err = serde_json::from_value::<TsValueFlows>(value)
        .expect_err("duplicate copied_functions key must fail deserialization");
    assert!(err.to_string().contains("duplicate key"), "{err}");
}
