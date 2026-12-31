//! The composition contract of package graphs: stitching the graphs of the
//! packages of a program gives the answers of analysing the program whole.
//!
//! The fixture is `tests/js-analysis-bench/composition`: an application and
//! two dependency packages under `node_modules`, with callbacks, factories,
//! prototype methods and a re-export crossing the package boundaries;
//! `composition-versions` holds two installs of one package. Each call site is
//! compared by a portable key, the install and the path inside it, so the two
//! sides agree on names without sharing run-local ids.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::analysis_api::ImportSyntax;
use crate::analysis_kernel::{AnalysisKernel, KernelInput, KernelOutput, PackageKernelOutput};
use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::points_to::facts::{PointsToBudgetStatus, PointsToStatus};
use crate::analysis_neutral::points_to::tiers::{Assumption, EdgeClaim, Inflow};
use crate::analysis_neutral::semantic_graph::constraints::ConstraintKind;
use crate::analysis_neutral::semantic_graph::facts::NodeKind;
use crate::analysis_neutral::solver::budget::SolverBudget;
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::ts::module_graph::selection::{
    SelectionOpenReason, SelectionOutput, SelectionRoot, select_from_entries,
};
use crate::ts::module_graph::{TsLoaderProfile, TsResolverConfig};
use crate::ts::points_to::package_graph::{
    OpenImport, StitchError, StitchTimings, Stitched, Tree, TsPackageGraph,
    build_selected_package_graphs, export, stitch, stitch_with_budget_and_timings,
    stitch_with_timings,
};
use crate::ts::points_to::{SiteAnswer, TsPointsToInputs, site_answers, solve_ts_points_to};

const REFINED: &[&str] = &[
    "syntax",
    "calls",
    "control_flow",
    "dataflow",
    "call_graph",
    "symbols",
    "references",
];

/// The typed answer at one call site, with every node named portably.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PortableAnswer {
    status: PointsToStatus,
    claim: EdgeClaim,
    targets: BTreeSet<String>,
}

impl PortableAnswer {
    fn new(status: PointsToStatus, claim: EdgeClaim, targets: BTreeSet<String>) -> Self {
        Self {
            status,
            claim: normalize_claim(claim),
            targets,
        }
    }

    fn legacy_claim_text(&self) -> String {
        format!("{:?} {:?}", self.status, self.claim)
    }

    fn exact_targets(&self) -> BTreeSet<&str> {
        if self.status == PointsToStatus::Present
            && matches!(
                self.claim,
                EdgeClaim::Exact(_) | EdgeClaim::Complete | EdgeClaim::ExactOpen(..)
            )
        {
            self.targets.iter().map(String::as_str).collect()
        } else {
            BTreeSet::new()
        }
    }

    fn conservative_targets(&self) -> BTreeSet<&str> {
        if self.status != PointsToStatus::Present
            || matches!(self.claim, EdgeClaim::Open(_) | EdgeClaim::Unassigned)
        {
            self.targets.iter().map(String::as_str).collect()
        } else {
            BTreeSet::new()
        }
    }

    fn is_open(&self) -> bool {
        self.status != PointsToStatus::Present
            || matches!(
                self.claim,
                EdgeClaim::Open(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Unassigned
            )
    }

    fn inflow(&self) -> Option<Inflow> {
        match self.claim {
            EdgeClaim::Open(inflow) | EdgeClaim::ExactOpen(_, inflow) => Some(inflow),
            EdgeClaim::Exact(_) | EdgeClaim::Complete | EdgeClaim::Unassigned => None,
        }
    }

    fn assumptions(&self) -> Vec<Assumption> {
        match &self.claim {
            EdgeClaim::Exact(assumptions) | EdgeClaim::ExactOpen(assumptions, _) => {
                let mut sorted = assumptions.clone();
                sorted.sort();
                sorted
            }
            EdgeClaim::Complete | EdgeClaim::Open(_) | EdgeClaim::Unassigned => Vec::new(),
        }
    }
}

fn normalize_claim(claim: EdgeClaim) -> EdgeClaim {
    match claim {
        EdgeClaim::Exact(mut assumptions) => {
            assumptions.sort();
            EdgeClaim::Exact(assumptions)
        }
        EdgeClaim::ExactOpen(mut assumptions, inflow) => {
            assumptions.sort();
            EdgeClaim::ExactOpen(assumptions, inflow)
        }
        other => other,
    }
}

/// Checks that no stitched answer makes a stronger or incomparable positive
/// claim than the whole-program oracle at any call site.
fn check_no_stronger(
    whole: &BTreeMap<String, PortableAnswer>,
    stitched: &BTreeMap<String, PortableAnswer>,
) -> Result<(), String> {
    for (site, s_ans) in stitched {
        let Some(w_ans) = whole.get(site) else {
            return Err(format!("stitched site `{site}` is missing from whole"));
        };
        check_site_no_stronger(site, w_ans, s_ans)?;
    }
    Ok(())
}

fn check_site_no_stronger(
    site: &str,
    whole: &PortableAnswer,
    stitched: &PortableAnswer,
) -> Result<(), String> {
    if matches!(stitched.claim, EdgeClaim::Unassigned) {
        return Ok(());
    }
    if stitched.status != PointsToStatus::Present {
        return Ok(());
    }
    if whole.status != PointsToStatus::Present {
        return Err(format!(
            "{site}: stitched promoted unresolved/incomplete whole status {:?} ({:?}) to {:?} {:?}",
            whole.status, whole.claim, stitched.status, stitched.claim
        ));
    }
    let assumptions_preserved = |required: &[Assumption], present: &[Assumption]| -> bool {
        let present_set = present.iter().copied().collect::<BTreeSet<_>>();
        required.iter().all(|req| present_set.contains(req))
    };
    match (&whole.claim, &stitched.claim) {
        (EdgeClaim::Unassigned, _) => Err(format!(
            "{site}: stitched promoted Unassigned to {:?}",
            stitched.claim
        )),
        (EdgeClaim::Exact(w_assump), EdgeClaim::Exact(s_assump)) => {
            if stitched.targets != whole.targets {
                return Err(format!(
                    "{site}: stitched Exact targets {:?} differ from whole {:?}",
                    stitched.targets, whole.targets
                ));
            }
            if !assumptions_preserved(w_assump, s_assump) {
                return Err(format!(
                    "{site}: stitched Exact lost assumptions: whole={w_assump:?} stitched={s_assump:?}"
                ));
            }
            Ok(())
        }
        (_, EdgeClaim::Exact(_)) => Err(format!(
            "{site}: stitched promoted {:?} to Exact ({:?})",
            whole.claim, stitched.claim
        )),
        (EdgeClaim::Complete, EdgeClaim::Complete) => {
            if stitched.targets != whole.targets {
                return Err(format!(
                    "{site}: stitched Complete targets {:?} differ from whole {:?}",
                    stitched.targets, whole.targets
                ));
            }
            Ok(())
        }
        (_, EdgeClaim::Complete) => Err(format!(
            "{site}: stitched promoted or dropped assumptions from {:?} to Complete",
            whole.claim
        )),
        (EdgeClaim::ExactOpen(w_assump, w_inflow), EdgeClaim::ExactOpen(s_assump, s_inflow)) => {
            if stitched.targets != whole.targets {
                return Err(format!(
                    "{site}: stitched ExactOpen targets {:?} differ from whole {:?}",
                    stitched.targets, whole.targets
                ));
            }
            if w_inflow != s_inflow {
                return Err(format!(
                    "{site}: stitched ExactOpen inflow {s_inflow:?} differs from whole {w_inflow:?}"
                ));
            }
            if !assumptions_preserved(w_assump, s_assump) {
                return Err(format!(
                    "{site}: stitched ExactOpen lost assumptions: whole={w_assump:?} stitched={s_assump:?}"
                ));
            }
            Ok(())
        }
        (EdgeClaim::Exact(w_assump), EdgeClaim::ExactOpen(s_assump, _)) => {
            if stitched.targets != whole.targets {
                return Err(format!(
                    "{site}: stitched ExactOpen targets {:?} differ from whole Exact {:?}",
                    stitched.targets, whole.targets
                ));
            }
            let required = w_assump
                .iter()
                .copied()
                .filter(|a| *a != Assumption::NoInwardFlow)
                .collect::<Vec<_>>();
            if !assumptions_preserved(&required, s_assump) {
                return Err(format!(
                    "{site}: stitched ExactOpen lost whole Exact assumptions: whole={w_assump:?} stitched={s_assump:?}"
                ));
            }
            Ok(())
        }
        (_, EdgeClaim::ExactOpen(..)) => Err(format!(
            "{site}: stitched promoted {:?} to {:?}",
            whole.claim, stitched.claim
        )),
        (EdgeClaim::Open(w_inflow), EdgeClaim::Open(s_inflow))
        | (EdgeClaim::ExactOpen(_, w_inflow), EdgeClaim::Open(s_inflow)) => {
            if w_inflow != s_inflow {
                return Err(format!(
                    "{site}: stitched Open({s_inflow:?}) is incomparable with whole {:?} ({w_inflow:?})",
                    whole.claim
                ));
            }
            if !stitched.targets.is_subset(&whole.targets) {
                return Err(format!(
                    "{site}: stitched Open has target(s) absent from whole: whole={:?} stitched={:?}",
                    whole.targets, stitched.targets
                ));
            }
            Ok(())
        }
        (EdgeClaim::Exact(_) | EdgeClaim::Complete, EdgeClaim::Open(_)) => {
            if !stitched.targets.is_subset(&whole.targets) {
                return Err(format!(
                    "{site}: stitched Open has target(s) absent from whole closed set: whole={:?} stitched={:?}",
                    whole.targets, stitched.targets
                ));
            }
            Ok(())
        }
        (_, EdgeClaim::Unassigned) => unreachable!(),
    }
}

fn assert_no_stronger(
    whole: &BTreeMap<String, PortableAnswer>,
    stitched: &BTreeMap<String, PortableAnswer>,
) {
    if let Err(err) = check_no_stronger(whole, stitched) {
        panic!("stitched made a stronger or incomparable claim: {err}");
    }
}

/// Strict, typed equality check between whole-program and stitched answers.
fn assert_answers_equal(
    whole: &BTreeMap<String, PortableAnswer>,
    stitched: &BTreeMap<String, PortableAnswer>,
) {
    assert!(!whole.is_empty(), "expected non-empty call site answers");
    assert_no_stronger(whole, stitched);
    let whole_keys = whole.keys().collect::<BTreeSet<_>>();
    let stitched_keys = stitched.keys().collect::<BTreeSet<_>>();
    assert_eq!(
        stitched_keys,
        whole_keys,
        "call site key sets differ: only_whole={:?}, only_stitched={:?}",
        whole_keys.difference(&stitched_keys).collect::<Vec<_>>(),
        stitched_keys.difference(&whole_keys).collect::<Vec<_>>(),
    );
    for (site, w_ans) in whole {
        let s_ans = &stitched[site];
        assert_eq!(s_ans.status, w_ans.status, "{site}: status differs");
        assert_eq!(s_ans.is_open(), w_ans.is_open(), "{site}: openness differs");
        assert_eq!(s_ans.inflow(), w_ans.inflow(), "{site}: inflow differs");
        assert_eq!(
            s_ans.assumptions(),
            w_ans.assumptions(),
            "{site}: assumptions differ"
        );
        assert_eq!(
            s_ans.exact_targets(),
            w_ans.exact_targets(),
            "{site}: exact targets differ"
        );
        assert_eq!(
            s_ans.conservative_targets(),
            w_ans.conservative_targets(),
            "{site}: conservative targets differ"
        );
        assert_eq!(s_ans, w_ans, "{site}: full typed answer differs");
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/js-analysis-bench")
        .join(name)
}

/// Copies the fixture out of the repository, so the repository's ignore
/// files do not hide its `node_modules`.
fn stage(into: &Path) {
    copy_tree(&fixture("composition"), into);
}

fn copy_tree(from: &Path, into: &Path) {
    std::fs::create_dir_all(into).expect("create staged directory");
    let mut entries = std::fs::read_dir(from)
        .expect("read fixture directory")
        .map(|entry| entry.expect("fixture entry").path())
        .collect::<Vec<_>>();
    entries.sort();
    for entry in entries {
        let target = into.join(entry.file_name().expect("entry name"));
        if entry.is_dir() {
            copy_tree(&entry, &target);
        } else {
            std::fs::copy(&entry, &target).expect("copy fixture file");
        }
    }
}

/// Runs the kernel over `root` with the refined plan, analysing the files
/// under `node_modules` as well.
fn run(root: &Path) -> KernelOutput {
    run_excluding(root, &["**/.git/**"])
}

fn run_excluding(root: &Path, exclude: &[&str]) -> KernelOutput {
    let mut loaded = load_config(root).expect("default config loads");
    loaded.config.workspace.exclude = exclude.iter().map(|glob| glob.to_string()).collect();
    loaded.respect_gitignore = false;
    let plan = AnalysisPlan::from_capability_names_for_test(REFINED);
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: "config",
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("kernel should run")
}

fn run_package_excluding(root: &Path, exclude: &[&str]) -> PackageKernelOutput {
    let mut loaded = load_config(root).expect("default config loads");
    loaded.config.workspace.exclude = exclude.iter().map(|glob| glob.to_string()).collect();
    loaded.respect_gitignore = false;
    let plan = AnalysisPlan::from_capability_names_for_test(REFINED);
    AnalysisKernel::run_for_package_graph(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: "config",
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("package kernel should run")
}

/// The answers of analysing `root` as one program, keyed by call site.
fn whole_program_answers(root: &Path) -> BTreeMap<String, PortableAnswer> {
    let output = run(root);
    whole_program_answers_from_db(&output.db)
}

fn whole_program_answers_from_db(
    db: &impl crate::analysis_neutral::AnalysisHost,
) -> BTreeMap<String, PortableAnswer> {
    let interner = db.stable_key_interner();
    let inputs = TsPointsToInputs::from_db(db);
    let result = solve_ts_points_to(&interner, &inputs, &SolverBudget::default());
    assert!(
        result.points_to.budget_status == PointsToBudgetStatus::WithinBudget
            && result.points_to.budget_reasons.is_empty(),
        "whole-program solve hit budget: status={:?} reasons={:?}",
        result.points_to.budget_status,
        result.points_to.budget_reasons
    );

    let path_of = |file| {
        db.file(file)
            .map(|file| {
                let (package, path) = install_of(&file.relative_path);
                (package.to_string(), path.to_string())
            })
            .expect("every fact names an analysed file")
    };
    let functions = db
        .functions()
        .iter()
        .map(|function| (function.id, function))
        .collect::<BTreeMap<_, _>>();
    let callsites = db
        .call_sites()
        .iter()
        .map(|site| (site.id, site))
        .collect::<BTreeMap<_, _>>();
    let node_key = db
        .semantic_nodes()
        .iter()
        .filter_map(|node| {
            let key = match node.kind {
                NodeKind::Function(id) => {
                    let function = functions.get(&id)?;
                    let (package, path) = path_of(function.file);
                    format!(
                        "{package}:{path}@{}..{}#{}",
                        function.span.start_byte, function.span.end_byte, function.name
                    )
                }
                NodeKind::Callsite(id) => {
                    let site = callsites.get(&id)?;
                    let _caller = functions
                        .get(&site.caller)
                        .expect("every call site must have a mapped caller function");
                    let (package, path) = path_of(site.file);
                    format!(
                        "{package}:{path}@{}..{}",
                        site.span.start_byte, site.span.end_byte
                    )
                }
                _ => return None,
            };
            Some((node.id, key))
        })
        .collect::<BTreeMap<_, _>>();
    portable(&site_answers(&inputs, &result), &node_key)
}

fn portable(
    answers: &[SiteAnswer],
    node_key: &BTreeMap<crate::analysis_neutral::ids::SemanticNodeId, String>,
) -> BTreeMap<String, PortableAnswer> {
    let mut map = BTreeMap::new();
    for answer in answers {
        let site = node_key
            .get(&answer.callsite)
            .unwrap_or_else(|| panic!("unmapped callsite node {:?}", answer.callsite))
            .clone();
        let mut targets = BTreeSet::new();
        for target in &answer.targets {
            let target_key = node_key
                .get(target)
                .unwrap_or_else(|| panic!("unmapped target node {target:?} at {site}"))
                .clone();
            assert!(
                targets.insert(target_key.clone()),
                "duplicate portable target key `{target_key}` at {site} in whole-program answers"
            );
        }
        let previous = map.insert(
            site.clone(),
            PortableAnswer::new(answer.status, answer.claim.clone(), targets),
        );
        assert!(
            previous.is_none(),
            "duplicate callsite key `{site}` in whole-program answers"
        );
    }
    map
}

/// The package roots of a tree laid out like npm lays one out: the root
/// package `.` first, then each directory with a `package.json` under a
/// `node_modules`, named the way [`install_of`] names its files.
fn package_roots(root: &Path) -> Vec<(String, PathBuf)> {
    let mut roots = vec![(".".to_string(), root.to_path_buf())];
    collect_modules(root, root, &mut roots);
    roots
}

fn collect_modules(root: &Path, package: &Path, roots: &mut Vec<(String, PathBuf)>) {
    let sorted_entries = |dir: &Path| {
        let mut entries = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.expect("tree entry").path())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        entries.sort();
        entries
    };
    for entry in sorted_entries(&package.join("node_modules")) {
        let scoped = entry
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('@'));
        let packages = if scoped {
            sorted_entries(&entry)
        } else {
            vec![entry]
        };
        for module in packages {
            if !module.join("package.json").is_file() {
                continue;
            }
            let relative = module
                .strip_prefix(root)
                .expect("a module lies inside its tree")
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let manifest = format!("{relative}/package.json");
            let (name, _) = install_of(&manifest);
            roots.push((name.to_string(), module.clone()));
            collect_modules(root, &module, roots);
        }
    }
}

/// One package graph per package of the staged fixture, named and rooted.
fn fixture_graphs(root: &Path) -> Result<Vec<(String, PathBuf, TsPackageGraph)>, String> {
    package_roots(root)
        .into_iter()
        .map(|(name, package_root)| {
            let graph = package_graph_of(&package_root)?;
            Ok((name, package_root, graph))
        })
        .collect()
}

fn tree_of(packages: &[(String, PathBuf, TsPackageGraph)]) -> Tree {
    let on_disk = packages
        .iter()
        .map(|(name, root, graph)| (name.as_str(), root.as_path(), graph))
        .collect::<Vec<_>>();
    Tree::on_disk(&on_disk)
}

fn named(packages: &[(String, PathBuf, TsPackageGraph)]) -> Vec<(&str, &TsPackageGraph)> {
    packages
        .iter()
        .map(|(name, _, graph)| (name.as_str(), graph))
        .collect()
}

/// The answers of building one package graph per package, round-tripping each
/// through JSON, and stitching them.
fn stitched_answers(root: &Path) -> Result<BTreeMap<String, PortableAnswer>, String> {
    let packages = fixture_graphs(root)?
        .into_iter()
        .map(|(name, package_root, graph)| {
            let text = serde_json::to_string(&graph).map_err(|error| error.to_string())?;
            let round_tripped: TsPackageGraph =
                serde_json::from_str(&text).map_err(|error| error.to_string())?;
            assert_eq!(
                round_tripped, graph,
                "package graph JSON round-trip differs"
            );
            Ok((name, package_root, round_tripped))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let graphs = named(&packages);
    let stitched = stitch(&graphs, &tree_of(&packages)).map_err(|error| error.to_string())?;
    if !stitched.open_imports.is_empty() {
        return Err(format!("imports left open: {:?}", stitched.open_imports));
    }
    Ok(stitched_portable(&stitched, &graphs))
}

/// The package graph of the package rooted at `root`, analysed alone: the
/// packages under its `node_modules` are other graphs.
fn package_graph_of(root: &Path) -> Result<TsPackageGraph, String> {
    let pkg = run_package_excluding(root, &["**/.git/**", "**/node_modules/**"]);
    let capture = pkg
        .ts_capture
        .ok_or_else(|| "missing TS value-flow capture for package graph export".to_string())?;
    export(&pkg.output.db, capture, root, None).map_err(|error| error.to_string())
}

/// The stitched answers keyed like [`whole_program_answers`]: a node's
/// portable key is its package with the key its own graph gives it.
fn stitched_portable(
    stitched: &Stitched,
    graphs: &[(&str, &TsPackageGraph)],
) -> BTreeMap<String, PortableAnswer> {
    let mut key_of = BTreeMap::new();
    for (name, graph) in graphs {
        let text = |node: u32| format!("{name}\0{}", graph.nodes[node as usize]);
        let mut functions = BTreeMap::new();
        for function in &graph.functions {
            functions.insert(function.node, function);
            key_of.insert(
                text(function.node),
                format!(
                    "{name}:{}@{}..{}#{}",
                    function.identity.path, function.start, function.end, function.name
                ),
            );
        }
        for site in &graph.callsites {
            let caller = functions.get(&site.caller).unwrap_or_else(|| {
                panic!(
                    "{name}: callsite node {} references missing caller {}",
                    site.node, site.caller
                )
            });
            key_of.insert(
                text(site.node),
                format!(
                    "{name}:{}@{}..{}",
                    caller.identity.path, site.start, site.end
                ),
            );
        }
    }
    let key = |node: u32| {
        let qualified = stitched
            .nodes
            .get(node as usize)
            .unwrap_or_else(|| panic!("stitched node index {node} out of bounds"));
        key_of
            .get(qualified)
            .unwrap_or_else(|| panic!("unmapped stitched node `{qualified}`"))
            .clone()
    };
    let mut map = BTreeMap::new();
    for site in &stitched.sites {
        let site_key = key(site.callsite);
        let mut targets = BTreeSet::new();
        for target in &site.targets {
            let target_key = key(*target);
            assert!(
                targets.insert(target_key.clone()),
                "duplicate portable target key `{target_key}` at {site_key} in stitched answers"
            );
        }
        let previous = map.insert(
            site_key.clone(),
            PortableAnswer::new(site.status, site.claim.clone(), targets),
        );
        assert!(
            previous.is_none(),
            "duplicate callsite key `{site_key}` in stitched answers"
        );
    }
    map
}

#[test]
fn stitched_package_graphs_answer_as_the_whole_program() {
    let temp = tempfile::tempdir().expect("tempdir");
    stage(temp.path());
    let whole = whole_program_answers(temp.path());
    assert!(
        !whole.is_empty(),
        "the whole program has call sites to compare"
    );
    let stitched = stitched_answers(temp.path()).expect("stitch the package graphs");
    assert_answers_equal(&whole, &stitched);
}

/// A dependency whose module calls through a namespace object it also
/// re-exports and hands to code outside. Nothing can write a namespace
/// object, so the call is exact in the package's own graph, and the stitch
/// with a program that imports the namespace answers as the whole program.
#[test]
fn a_call_through_a_namespace_object_outside_code_holds_stitches_as_the_whole_program() {
    let temp = tempfile::tempdir().expect("tempdir");
    let write = |path: &str, text: &str| {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    };
    write("package.json", r#"{"name":"app","type":"module"}"#);
    write(
        "main.mjs",
        "import { build, core } from \"nslib\";\nbuild(\"a\");\ncore.other();\n",
    );
    write(
        "node_modules/nslib/package.json",
        r#"{"name":"nslib","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    write(
        "node_modules/nslib/index.mjs",
        "import * as core from \"./core.mjs\";\nexport * as core from \"./core.mjs\";\n\
         export function build(name) {\n  return core.make(name);\n}\nReflect.ownKeys(core);\n",
    );
    write(
        "node_modules/nslib/core.mjs",
        "export function make(name) { return { name }; }\nexport function other() {}\n",
    );
    let whole = whole_program_answers(temp.path());
    let stitched = stitched_answers(temp.path()).expect("stitch the package graphs");
    assert_answers_equal(&whole, &stitched);
    let through_namespace = whole
        .values()
        .find(|answer| {
            answer
                .targets
                .iter()
                .any(|target| target.ends_with("#make"))
        })
        .expect("the call through the namespace object has a target");
    assert_eq!(through_namespace.targets.len(), 1);
    assert!(
        matches!(through_namespace.claim, EdgeClaim::Exact(_)),
        "the call claims {:?}",
        through_namespace.claim
    );
}

/// The functions the answers name at the call whose targets include one
/// ending in `#<function>`, with the claim of that call.
fn answer_reaching<'a>(
    answers: &'a BTreeMap<String, PortableAnswer>,
    function: &str,
) -> &'a PortableAnswer {
    let suffix = format!("#{function}");
    answers
        .values()
        .find(|answer| {
            answer
                .targets
                .iter()
                .any(|target| target.ends_with(&suffix))
        })
        .unwrap_or_else(|| panic!("no call reaches {function}: {answers:?}"))
}

/// A dependency exports an object, hands it to outside code and calls one of
/// its fields, where it stores one function. Alone, its graph claims that
/// function exactly, under the assumption that no other package writes the
/// field. `writes_field` adds a program that does write it.
fn stage_exported_field(root: &Path, writes_field: bool) {
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    };
    write("package.json", r#"{"name":"app"}"#);
    let patch = if writes_field {
        "function patched() { return 2; }\nlib.api.step = patched;\n"
    } else {
        ""
    };
    write(
        "main.js",
        &format!("var lib = require(\"fieldlib\");\n{patch}lib.run();\n"),
    );
    write(
        "node_modules/fieldlib/package.json",
        r#"{"name":"fieldlib","version":"1.0.0","main":"index.js"}"#,
    );
    write(
        "node_modules/fieldlib/index.js",
        "function step() { return 1; }\nvar api = { step: step };\n\
         function run() {\n  return api.step();\n}\n\
         module.exports = { api: api, run: run };\nReflect.ownKeys(api);\n",
    );
}

/// The claim of a package graph alone does not carry over: the stitch solves
/// the union again, so the exact claim that assumed no other package writes
/// the exported field is checked against the packages it is stitched with.
/// With a program that only calls the dependency, the claim stands. With one
/// that writes the field, the call has two candidates and claims neither.
#[test]
fn an_exact_claim_that_assumes_no_outside_field_write_is_checked_at_the_stitch() {
    let alone = tempfile::tempdir().expect("tempdir");
    stage_exported_field(alone.path(), false);
    let whole = whole_program_answers(alone.path());
    let stitched = stitched_answers(alone.path()).expect("stitch the package graphs");
    assert_eq!(stitched, whole);
    let call = answer_reaching(&stitched, "step");
    assert_eq!(call.targets.len(), 1);
    assert!(
        matches!(
            &call.claim,
            EdgeClaim::ExactOpen(assumptions, _)
                if assumptions.contains(&Assumption::NoOutsideFieldWrite)
        ),
        "the call claims {:?}",
        call.claim
    );

    let written = tempfile::tempdir().expect("tempdir");
    stage_exported_field(written.path(), true);
    let whole = whole_program_answers(written.path());
    let stitched = stitched_answers(written.path()).expect("stitch the package graphs");
    assert_eq!(stitched, whole);
    let call = answer_reaching(&stitched, "step");
    assert_eq!(
        call.targets.len(),
        2,
        "the write of the other package is a second candidate: {call:?}"
    );
    assert!(
        call.targets
            .iter()
            .any(|target| target.ends_with("#patched")),
        "{call:?}"
    );
    assert!(
        !matches!(call.claim, EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..)),
        "the call still claims {:?}",
        call.claim
    );
}

/// Two installs of one package, `dual` at the top and another version of it
/// under `outer`, are two packages: each import reaches the install Node
/// resolves from its file, and the stitch of their graphs answers as the
/// whole program.
#[test]
fn two_installs_of_one_package_stitch_as_the_whole_program() {
    let temp = tempfile::tempdir().expect("tempdir");
    copy_tree(&fixture("composition-versions"), temp.path());
    let whole = whole_program_answers(temp.path());
    let stitched = stitched_answers(temp.path()).expect("stitch the package graphs");
    assert_answers_equal(&whole, &stitched);

    let targets = whole
        .values()
        .flat_map(|answer| answer.targets.iter().map(String::as_str))
        .collect::<Vec<_>>();
    for name in ["runOne", "runTwo", "outerRun"] {
        assert_eq!(
            targets
                .iter()
                .filter(|target| target.ends_with(&format!("#{name}")))
                .count(),
            1,
            "one call reaches {name}: {whole:?}"
        );
    }
}

#[test]
fn the_stitch_does_not_depend_on_the_order_of_the_graphs() {
    let temp = tempfile::tempdir().expect("tempdir");
    stage(temp.path());
    let packages = fixture_graphs(temp.path()).expect("package graphs");
    let tree = tree_of(&packages);
    let graphs = named(&packages);
    let mut reversed = graphs.clone();
    reversed.reverse();
    let rotated = [&graphs[1..], &graphs[..1]].concat();
    let stitched = stitch(&graphs, &tree).expect("stitch");
    assert_eq!(stitch(&reversed, &tree).expect("stitch"), stitched);
    assert_eq!(stitch(&rotated, &tree).expect("stitch"), stitched);
}

/// A program whose packages each make calls of their own, and which imports
/// one package both by `require` and by `import`.
fn write_local_calls(root: &Path) {
    let files: [(&str, &str); 5] = [
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        (
            "main.js",
            "const lib = require(\"libx\");\nfunction local() { return 1; }\nlocal();\nlib.run();\n",
        ),
        (
            "esm.mjs",
            "import { run } from \"libx\";\nfunction twice() { run(); run(); }\ntwice();\n",
        ),
        (
            "node_modules/libx/package.json",
            r#"{"name":"libx","version":"1.0.0","exports":{"import":"./index.mjs","require":"./index.js"}}"#,
        ),
        (
            "node_modules/libx/index.js",
            "function helper() { return 2; }\nfunction run() { return helper(); }\nmodule.exports = { run };\n",
        ),
    ];
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create dir");
        std::fs::write(path, text).expect("write file");
    }
    std::fs::write(
        root.join("node_modules/libx/index.mjs"),
        "function helper() { return 2; }\nexport function run() { return helper(); }\n",
    )
    .expect("write file");
}

#[test]
fn the_stitch_keeps_every_edge_a_graph_found_alone() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_local_calls(temp.path());
    let packages = [
        (".", temp.path().to_path_buf()),
        ("node_modules/libx", temp.path().join("node_modules/libx")),
    ]
    .into_iter()
    .map(|(name, root)| {
        let graph = package_graph_of(&root).expect("package graph");
        (name.to_string(), root, graph)
    })
    .collect::<Vec<_>>();
    let graphs = named(&packages);
    let stitched = stitch(&graphs, &tree_of(&packages)).expect("stitch");
    assert!(stitched.open_imports.iter().any(|open| {
        open.file == "main.js" && open.specifier == "libx" && open.reason == "no_single_target"
    }));
    assert_eq!(
        stitched_portable(&stitched, &graphs),
        whole_program_answers(temp.path())
    );

    let number = stitched
        .nodes
        .iter()
        .enumerate()
        .map(|(at, text)| (text.as_str(), at as u32))
        .collect::<BTreeMap<_, _>>();
    let answers = stitched
        .sites
        .iter()
        .map(|site| (site.callsite, &site.targets))
        .collect::<BTreeMap<_, _>>();
    let mut checked = 0;
    for (name, graph) in &graphs {
        let global = |node: u32| number[format!("{name}\0{}", graph.nodes[node as usize]).as_str()];
        for site in &graph.sites {
            let targets = answers[&global(site.callsite)];
            for target in &site.targets {
                assert!(
                    targets.contains(&global(*target)),
                    "{name}: the stitch lost an edge of the graph alone"
                );
                checked += 1;
            }
        }
    }
    assert!(checked >= 2, "each package found an edge of its own");
}

/// Writes `files`, each a path under `root` and its text.
fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create dir");
        std::fs::write(path, text).expect("write file");
    }
}

/// The answer at the call site that starts at byte `start` of `file`, the
/// package and path of a portable key.
fn answer_in<'a>(
    answers: &'a BTreeMap<String, PortableAnswer>,
    file: &str,
    start: usize,
) -> &'a PortableAnswer {
    let prefix = format!("{file}@{start}..");
    let mut found = answers.iter().filter(|(site, _)| site.starts_with(&prefix));
    let (_, answer) = found.next().expect("a call site starts there");
    assert!(
        found.next().is_none(),
        "one call site starts at {file}@{start}"
    );
    answer
}

/// Node loads an import in import mode from an ES module and a `require` in
/// require mode. By default `main.mjs` runs `import.cjs` and `main.cjs` runs
/// `require.cjs`. In `main.mjs`, enabling `require` selects the earlier
/// `require.cjs` instead. A `.js` file without a module type may load
/// either way (Node runs it as an ES module, a compiler may turn its import
/// into a `require`), so its call has no exact target.
#[test]
fn an_import_and_a_require_of_one_package_reach_the_files_of_their_modes() {
    let import = "import dual from \"dual\";\ndual.run();\n";
    let require = "const dual = require(\"dual\");\ndual.run();\n";
    let run = |text: &str| text.find("dual.run").expect("a run call");
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
            ("main.mjs", import),
            ("main.cjs", require),
            ("main.js", import),
            (
                "node_modules/dual/package.json",
                r#"{"name":"dual","version":"1.0.0","exports":{"require":"./require.cjs","import":"./import.cjs"}}"#,
            ),
            (
                "node_modules/dual/require.cjs",
                "function requireRun() {}\nmodule.exports = { run: requireRun };\n",
            ),
            (
                "node_modules/dual/import.cjs",
                "function importRun() {}\nmodule.exports = { run: importRun };\n",
            ),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let packages = [
        (".", temp.path().to_path_buf()),
        ("node_modules/dual", temp.path().join("node_modules/dual")),
    ]
    .into_iter()
    .map(|(name, root)| {
        let graph = package_graph_of(&root).expect("package graph");
        (name.to_string(), root, graph)
    })
    .collect::<Vec<_>>();
    let graphs = named(&packages);
    let stitched = stitch(&graphs, &tree_of(&packages)).expect("stitch");
    assert_answers_equal(&whole, &stitched_portable(&stitched, &graphs));

    let ends_with = |answer: &PortableAnswer, name: &str| {
        !answer.targets.is_empty()
            && answer
                .targets
                .iter()
                .all(|target| target.ends_with(&format!("#{name}")))
    };
    let esm = answer_in(&whole, ".:main.mjs", run(import));
    assert_eq!(esm.targets.len(), 2, "main.mjs: {esm:?}");
    assert!(
        esm.targets
            .iter()
            .any(|target| target.ends_with("#importRun"))
    );
    assert!(
        esm.targets
            .iter()
            .any(|target| target.ends_with("#requireRun"))
    );
    assert!(
        matches!(esm.claim, EdgeClaim::Open(_) | EdgeClaim::ExactOpen(..)),
        "main.mjs: {esm:?}"
    );
    let cjs = answer_in(&whole, ".:main.cjs", run(require));
    assert!(ends_with(cjs, "requireRun"), "main.cjs: {cjs:?}");
    let either = answer_in(&whole, ".:main.js", run(import));
    assert!(
        !matches!(
            either.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
        ),
        "main.js: {either:?}"
    );
    assert!(
        stitched
            .open_imports
            .iter()
            .any(|open| open.file == "main.js" && open.specifier == "dual"),
        "the import of main.js is left open: {:?}",
        stitched.open_imports
    );
}

#[test]
fn a_package_whose_main_and_module_fields_differ_claims_neither_file_exactly() {
    // Node loads `main` for an import and a require alike; a bundler loads
    // `module` or `browser` first, so no one file is the package's.
    let import = "import fields from \"fields\";\nfields.run();\n";
    let require = "const fields = require(\"fields\");\nfields.run();\n";
    let run = |text: &str| text.find("fields.run").expect("a run call");
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
            ("main.mjs", import),
            ("main.cjs", require),
            (
                "node_modules/fields/package.json",
                r#"{"name":"fields","version":"1.0.0","main":"./main.cjs","module":"./module.mjs","browser":"./browser.cjs"}"#,
            ),
            (
                "node_modules/fields/main.cjs",
                "function mainRun() {}\nmodule.exports = { run: mainRun };\n",
            ),
            (
                "node_modules/fields/module.mjs",
                "function moduleRun() {}\nexport default { run: moduleRun };\n",
            ),
            (
                "node_modules/fields/browser.cjs",
                "function browserRun() {}\nmodule.exports = { run: browserRun };\n",
            ),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let packages = [
        (".", temp.path().to_path_buf()),
        (
            "node_modules/fields",
            temp.path().join("node_modules/fields"),
        ),
    ]
    .into_iter()
    .map(|(name, root)| {
        let graph = package_graph_of(&root).expect("package graph");
        (name.to_string(), root, graph)
    })
    .collect::<Vec<_>>();
    let graphs = named(&packages);
    let stitched = stitch(&graphs, &tree_of(&packages)).expect("stitch");
    assert_answers_equal(&whole, &stitched_portable(&stitched, &graphs));

    // Each file a loader may run is a conservative target. A `require` of
    // `module.mjs` returns its namespace, whose `run` is undefined.
    for (file, text, runs) in [
        (
            "main.mjs",
            import,
            &["#mainRun", "#moduleRun", "#browserRun"][..],
        ),
        ("main.cjs", require, &["#mainRun", "#browserRun"][..]),
    ] {
        let answer = answer_in(&whole, &format!(".:{file}"), run(text));
        assert!(
            !matches!(
                answer.claim,
                EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
            ),
            "{file}: {answer:?}"
        );
        for run in runs {
            assert!(
                answer.targets.iter().any(|target| target.ends_with(run)),
                "{file} may reach {run}: {answer:?}"
            );
        }
        assert!(
            stitched
                .open_imports
                .iter()
                .any(|open| open.file == file && open.specifier == "fields"),
            "the import of {file} is left open: {:?}",
            stitched.open_imports
        );
    }
}

/// The whole and stitched answers at `run()` of an ES module and a CommonJS
/// file of an app that loads `specifier` from the package `dual`, which has the
/// `manifest` and two files whose `run` are `nodeRun` and `browserRun`.
fn dual_answers(
    manifest: &str,
    specifier: &str,
    nested: &[(&str, &str)],
) -> (Vec<PortableAnswer>, Vec<(String, String)>) {
    let import = format!("import dual from \"{specifier}\";\ndual.run();\n");
    let require = format!("const dual = require(\"{specifier}\");\ndual.run();\n");
    let node = "function nodeRun() {}\nmodule.exports = { run: nodeRun };\n";
    let browser = "function browserRun() {}\nmodule.exports = { run: browserRun };\n";
    let temp = tempfile::tempdir().expect("tempdir");
    let mut files = vec![
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        ("main.mjs", import.as_str()),
        ("main.cjs", require.as_str()),
        ("node_modules/dual/package.json", manifest),
        ("node_modules/dual/node.cjs", node),
        ("node_modules/dual/browser.cjs", browser),
    ];
    files.extend(
        nested
            .iter()
            .map(|(path, kind)| (*path, if *kind == "browser" { browser } else { node })),
    );
    write_files(temp.path(), &files);
    let whole = whole_program_answers(temp.path());
    let packages = [
        (".", temp.path().to_path_buf()),
        ("node_modules/dual", temp.path().join("node_modules/dual")),
    ]
    .into_iter()
    .map(|(name, root)| {
        let graph = package_graph_of(&root).expect("package graph");
        (name.to_string(), root, graph)
    })
    .collect::<Vec<_>>();
    let graphs = named(&packages);
    let stitched = stitch(&graphs, &tree_of(&packages)).expect("stitch");
    assert_answers_equal(&whole, &stitched_portable(&stitched, &graphs));
    let run = |text: &str| text.find("dual.run").expect("a run call");
    let answers = [("main.mjs", &import), ("main.cjs", &require)]
        .into_iter()
        .map(|(file, text)| answer_in(&whole, &format!(".:{file}"), run(text)).clone())
        .collect();
    let open = stitched
        .open_imports
        .iter()
        .map(|open| (open.file.clone(), open.specifier.clone()))
        .collect();
    (answers, open)
}

/// Asserts that neither file of the app claims one target for `run()`, that
/// `run()` may reach the `run` of both files, and that the stitch leaves both
/// imports open: Node and a bundler load different files of `dual`.
fn assert_split(manifest: &str, specifier: &str, nested: &[(&str, &str)]) {
    let (answers, open) = dual_answers(manifest, specifier, nested);
    for (file, answer) in ["main.mjs", "main.cjs"].into_iter().zip(&answers) {
        assert!(
            !matches!(
                answer.claim,
                EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
            ),
            "{file}: {answer:?}"
        );
        for run in ["#nodeRun", "#browserRun"] {
            assert!(
                answer.targets.iter().any(|target| target.ends_with(run)),
                "{file} may reach {run}: {answer:?}"
            );
        }
        assert!(
            open.contains(&(file.to_string(), specifier.to_string())),
            "the import of {file} is left open: {open:?}"
        );
    }
}

/// Node runs `node.cjs`; a bundle for the browser selects the `browser`
/// condition and runs `browser.cjs`.
#[test]
fn an_exports_map_with_a_browser_condition_claims_neither_file_exactly() {
    assert_split(
        r#"{"name":"dual","version":"1.0.0","exports":{"browser":"./browser.cjs","node":"./node.cjs","default":"./node.cjs"}}"#,
        "dual",
        &[],
    );
}

/// A condition nested below `node` is not selected where `node` is not.
#[test]
fn an_exports_map_with_nested_conditions_claims_neither_file_exactly() {
    assert_split(
        r#"{"name":"dual","version":"1.0.0","exports":{"node":{"import":"./node.cjs","require":"./node.cjs"},"default":"./browser.cjs"}}"#,
        "dual",
        &[],
    );
}

/// Node runs `node.cjs` and `node --conditions=worker` runs `browser.cjs`: a
/// nested map that selects none of its conditions selects nothing, and the
/// loader goes on to the next key of the outer map.
#[test]
fn a_nested_condition_map_that_may_select_nothing_claims_neither_file_exactly() {
    assert_split(
        r#"{"name":"dual","version":"1.0.0","exports":{"import":{"feature":"./node.cjs"},"worker":"./browser.cjs","default":"./node.cjs"}}"#,
        "dual",
        &[],
    );
}

/// `node --conditions=development` and a bundler in development runs
/// `browser.cjs`; plain Node runs `node.cjs`. Any condition a loader may be
/// given counts.
#[test]
fn an_exports_map_with_a_custom_condition_claims_neither_file_exactly() {
    assert_split(
        r#"{"name":"dual","version":"1.0.0","exports":{"development":"./browser.cjs","default":"./node.cjs"}}"#,
        "dual",
        &[],
    );
}

/// Node runs `node.cjs` and `node --conditions=worker` runs `worker.cjs`:
/// `run()` may reach either `run`, conservatively, and the stitch of the two
/// packages answers as the whole program.
#[test]
fn a_condition_map_that_names_two_files_reaches_both_conservatively() {
    let import = "import dual from 'dual';\ndual.run();\n";
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
            ("main.mjs", import),
            (
                "node_modules/dual/package.json",
                r#"{"name":"dual","version":"1.0.0","exports":{"import":{"feature":"./node.cjs"},"worker":"./worker.cjs","default":"./node.cjs"}}"#,
            ),
            (
                "node_modules/dual/node.cjs",
                "exports.run = function run() {};\n",
            ),
            (
                "node_modules/dual/worker.cjs",
                "exports.run = function run() {};\n",
            ),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let packages = [
        (".", temp.path().to_path_buf()),
        ("node_modules/dual", temp.path().join("node_modules/dual")),
    ]
    .into_iter()
    .map(|(name, root)| {
        let graph = package_graph_of(&root).expect("package graph");
        (name.to_string(), root, graph)
    })
    .collect::<Vec<_>>();
    let graphs = named(&packages);
    let stitched = stitch(&graphs, &tree_of(&packages)).expect("stitch");
    assert_answers_equal(&whole, &stitched_portable(&stitched, &graphs));
    let answer = answer_in(
        &whole,
        ".:main.mjs",
        import.find("dual.run").expect("a call"),
    );
    assert!(
        !matches!(
            answer.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
        ),
        "{answer:?}"
    );
    let files = answer
        .targets
        .iter()
        .map(|target| target.split('@').next().unwrap_or_default())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        files,
        BTreeSet::from(["node_modules/dual:node.cjs", "node_modules/dual:worker.cjs"]),
        "{answer:?}"
    );
}

/// The conditions below a subpath pattern take part too.
#[test]
fn an_exports_pattern_with_a_browser_condition_claims_neither_file_exactly() {
    assert_split(
        r#"{"name":"dual","version":"1.0.0","exports":{"./sub/*":{"browser":"./b/*.cjs","default":"./n/*.cjs"}}}"#,
        "dual/sub/x",
        &[
            ("node_modules/dual/b/x.cjs", "browser"),
            ("node_modules/dual/n/x.cjs", "node"),
        ],
    );
}

/// A bundler for the browser reads `browser` before `module`, so a `module`
/// that names Node's file does not make the answers agree.
#[test]
fn a_browser_field_beside_a_module_field_of_the_main_file_claims_neither_file_exactly() {
    assert_split(
        r#"{"name":"dual","version":"1.0.0","main":"./node.cjs","module":"./node.cjs","browser":"./browser.cjs"}"#,
        "dual",
        &[],
    );
}

/// The object form of the `browser` field replaces a file of the package.
#[test]
fn a_browser_field_that_replaces_the_main_file_claims_neither_file_exactly() {
    assert_split(
        r#"{"name":"dual","version":"1.0.0","main":"./node.cjs","browser":{"./node.cjs":"./browser.cjs"}}"#,
        "dual",
        &[],
    );
}

/// Every condition names one file, and the files declared for types load in
/// no runtime, so both imports link to that file.
#[test]
fn an_exports_map_whose_conditions_name_one_file_links_the_import() {
    let (answers, open) = dual_answers(
        r#"{"name":"dual","version":"1.0.0","exports":{"browser":"./node.cjs","default":"./node.cjs"}}"#,
        "dual",
        &[],
    );
    assert!(open.is_empty(), "{open:?}");
    for answer in &answers {
        assert_eq!(
            answer.targets,
            BTreeSet::from(["node_modules/dual:node.cjs@0..21#nodeRun".to_string()]),
            "{answer:?}"
        );
    }
}

#[test]
fn a_declaration_only_condition_leaves_the_runtime_import_open() {
    let (answers, open) = dual_answers(
        r#"{"name":"dual","version":"1.0.0","exports":{"types":"./index.d.ts","default":"./node.cjs"}}"#,
        "dual",
        &[],
    );
    assert_eq!(open.len(), 2, "{open:?}");
    for answer in answers {
        assert!(
            matches!(answer.claim, EdgeClaim::Open(_) | EdgeClaim::ExactOpen(..)),
            "{answer:?}"
        );
        assert_eq!(
            answer.targets,
            BTreeSet::from(["node_modules/dual:node.cjs@0..21#nodeRun".to_string()])
        );
    }
}

/// A package's `imports` map is conditional too: Node runs `n.cjs` and a
/// bundle for the browser runs `b.cjs`.
#[test]
fn a_conditional_package_import_claims_neither_file_exactly() {
    let import = "import dep from \"#dep\";\ndep.run();\n";
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            (
                "package.json",
                r##"{"name":"app","version":"1.0.0","imports":{"#dep":{"browser":"./b.cjs","default":"./n.cjs"}}}"##,
            ),
            ("main.mjs", import),
            (
                "b.cjs",
                "function browserRun() {}\nmodule.exports = { run: browserRun };\n",
            ),
            (
                "n.cjs",
                "function nodeRun() {}\nmodule.exports = { run: nodeRun };\n",
            ),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let answer = answer_in(
        &whole,
        ".:main.mjs",
        import.find("dep.run").expect("a run call"),
    );
    assert!(
        !matches!(
            answer.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
        ),
        "{answer:?}"
    );
}

/// A target of an `imports` or `exports` map may name the specifier it
/// came from, directly or through another package. Node fails to load such a
/// branch and takes the other; the resolver follows each alternative once.
#[test]
fn a_cycle_in_an_inactive_conditional_branch_resolves_the_active_target() {
    let import = "import { f } from \"#entry\";\nf();\nimport { f as g } from \"#a\";\ng();\nimport x from \"x\";\nx.run();\n";
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            (
                "package.json",
                r##"{"name":"app","version":"1.0.0","imports":{"#entry":{"worker":"#entry","default":"./target.mjs"},"#a":{"worker":"#b","default":"./target.mjs"},"#b":{"worker":"#a","default":"./target.mjs"}}}"##,
            ),
            ("main.mjs", import),
            ("target.mjs", "export function f() {}\n"),
            (
                "node_modules/x/package.json",
                r#"{"name":"x","version":"1.0.0","exports":{"worker":"y","default":"./x.cjs"}}"#,
            ),
            (
                "node_modules/x/x.cjs",
                "function xRun() {}\nmodule.exports = { run: xRun };\n",
            ),
            (
                "node_modules/y/package.json",
                r#"{"name":"y","version":"1.0.0","exports":{"worker":"x","default":"./y.cjs"}}"#,
            ),
            (
                "node_modules/y/y.cjs",
                "function yRun() {}\nmodule.exports = { run: yRun };\n",
            ),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let f = answer_in(&whole, ".:main.mjs", import.find("f()").expect("a call"));
    assert!(
        f.targets.iter().any(|target| target.ends_with("#f")),
        "{f:?}"
    );
    let g = answer_in(&whole, ".:main.mjs", import.find("g()").expect("a call"));
    assert!(
        g.targets.iter().any(|target| target.ends_with("#f")),
        "{g:?}"
    );
    let run = answer_in(&whole, ".:main.mjs", import.find("x.run").expect("a call"));
    assert!(
        run.targets.iter().any(|target| target.ends_with("#xRun")),
        "{run:?}"
    );
}

/// Re-exports and `require` chains may name each other in a cycle, and a
/// chain or a lattice of re-exports may be long. Node rejects or settles
/// each of them; the analysis finishes and keeps the target it can name.
#[test]
fn cycles_and_long_chains_of_modules_and_configs_finish() {
    const CHAIN: usize = 64;
    let main = "import { f } from \"./star-a.mjs\";\nf();\nimport { g } from \"./named-a.mjs\";\ng();\nimport * as ns from \"./ns-a.mjs\";\nns.ns.ns.h();\nimport { deep } from \"./chain/m0.mjs\";\ndeep();\nimport { wide } from \"./fan/l0_0.mjs\";\nwide();\nimport { shadow } from \"./shadow-a.mjs\";\nshadow();\n";
    let mut chain = (0..CHAIN)
        .map(|index| {
            (
                format!("chain/m{index}.mjs"),
                format!("export * from \"./m{}.mjs\";\n", index + 1),
            )
        })
        .collect::<Vec<_>>();
    chain.push((
        format!("chain/m{CHAIN}.mjs"),
        "export function deep() {}\n".to_string(),
    ));
    // Every file of a level re-exports every file of the next one, so the
    // paths through the levels are many more than the files.
    const LEVELS: usize = 12;
    const WIDTH: usize = 12;
    for level in 0..LEVELS {
        for index in 0..WIDTH {
            let text = (0..WIDTH)
                .map(|next| format!("export * from \"./l{}_{next}.mjs\";\n", level + 1))
                .collect::<String>();
            chain.push((format!("fan/l{level}_{index}.mjs"), text));
        }
    }
    for index in 0..WIDTH {
        let text = if index == WIDTH - 1 {
            "export function wide() {}\n"
        } else {
            ""
        };
        chain.push((format!("fan/l{LEVELS}_{index}.mjs"), text.to_string()));
    }
    let mut files = vec![
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        ("main.mjs", main),
        (
            "star-a.mjs",
            "export * from \"./star-b.mjs\";\nexport function f() {}\n",
        ),
        ("star-b.mjs", "export * from \"./star-a.mjs\";\n"),
        ("named-a.mjs", "export { g } from \"./named-b.mjs\";\n"),
        ("named-b.mjs", "export { g } from \"./named-a.mjs\";\n"),
        (
            "ns-a.mjs",
            "export * as ns from \"./ns-a.mjs\";\nexport function h() {}\n",
        ),
        (
            "shadow-a.mjs",
            "export * from \"./shadow-b.mjs\";\nexport function shadow() {}\n",
        ),
        ("shadow-b.mjs", "export function shadow() {}\n"),
        ("req-a.cjs", "module.exports = require(\"./req-b.cjs\");\n"),
        ("req-b.cjs", "module.exports = require(\"./req-a.cjs\");\n"),
        ("req.cjs", "const r = require(\"./req-a.cjs\");\nr.run();\n"),
        (
            "types.ts",
            "import { k } from \"./types-b\";\nexport { k };\nk();\n",
        ),
        ("types-b.ts", "export { k } from \"./types\";\n"),
    ];
    files.extend(
        chain
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str())),
    );
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(temp.path(), &files);
    let whole = whole_program_answers(temp.path());
    for (call, target) in [
        ("f()", ".:star-a.mjs@"),
        ("ns.ns.ns.h()", ".:ns-a.mjs@"),
        ("wide()", ".:fan/l12_11.mjs@"),
        ("shadow()", ".:shadow-a.mjs@"),
        ("deep()", ".:chain/"),
    ] {
        let answer = answer_in(&whole, ".:main.mjs", main.find(call).expect("a call"));
        assert!(
            answer.targets.iter().all(|name| name.starts_with(target)),
            "{call}: {answer:?}"
        );
        assert!(
            call == "deep()" || !answer.targets.is_empty(),
            "{call}: {answer:?}"
        );
    }
}

/// TypeScript rejects a `tsconfig.json` whose `extends` come back to it;
/// the analysis finishes and links no import through it.
#[test]
fn a_cycle_of_tsconfig_extends_finishes() {
    let main = "import { f } from \"./lib\";\nf();\n";
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
            ("tsconfig.json", r#"{"extends":"./base.json"}"#),
            ("base.json", r#"{"extends":"./tsconfig.json"}"#),
            ("main.ts", main),
            ("lib.ts", "export function f() {}\n"),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let answer = answer_in(&whole, ".:main.ts", main.find("f()").expect("a call"));
    assert!(
        answer
            .targets
            .iter()
            .all(|name| name.starts_with(".:lib.ts@")),
        "{answer:?}"
    );
}

/// A `tsconfig.json` whose `extends` run through `links` configs.
fn tsconfig_chain_answer(links: usize) -> PortableAnswer {
    let main = "import { f } from \"./f\";\nf();\n";
    let mut files = vec![
        (
            "package.json".to_string(),
            r#"{"name":"app","version":"1.0.0"}"#.to_string(),
        ),
        (
            "tsconfig.json".to_string(),
            r#"{"extends":"./configs/c0.json"}"#.to_string(),
        ),
        ("main.ts".to_string(), main.to_string()),
        ("f.ts".to_string(), "export function f() {}\n".to_string()),
        (format!("configs/c{links}.json"), "{}".to_string()),
    ];
    files.extend((0..links).map(|index| {
        (
            format!("configs/c{index}.json"),
            format!("{{\"extends\":\"./c{}.json\"}}", index + 1),
        )
    }));
    let files = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(temp.path(), &files);
    let whole = whole_program_answers(temp.path());
    answer_in(&whole, ".:main.ts", main.find("f()").expect("a call")).clone()
}

/// A chain of `extends` as long as a project writes links the import; one
/// longer than the configuration walk follows is reported unknown, and the
/// analysis finishes rather than exhausting its stack.
#[test]
fn a_ten_thousand_link_tsconfig_extends_chain_finishes_with_an_unknown() {
    let short = tsconfig_chain_answer(64);
    assert_eq!(short.targets.len(), 1, "{short:?}");
    assert!(
        short
            .targets
            .iter()
            .next()
            .is_some_and(|target| target.starts_with(".:f.ts@")),
        "{short:?}"
    );
    let long = tsconfig_chain_answer(10_000);
    assert!(
        long.targets.iter().all(|name| name.starts_with(".:f.ts@")),
        "{long:?}"
    );
    assert!(
        !matches!(
            long.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
        ),
        "{long:?}"
    );
}

/// A `package.json` nested deeper than a manifest may be is not read: Node
/// gives up on it with a `RangeError`, and the import of its package is
/// reported unknown, in the whole program and in the stitch, rather than
/// aborting the analysis.
#[test]
fn a_ten_thousand_deep_exports_map_finishes_with_an_unknown() {
    let depth = 10_000;
    let manifest = format!(
        "{{\"name\":\"duo\",\"version\":\"1.0.0\",\"exports\":{}\"./f.mjs\"{}}}",
        "{\"default\":".repeat(depth),
        "}".repeat(depth)
    );
    let main = "import { f } from \"duo\";\nf();\n";
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","type":"module"}"#,
            ),
            ("main.mjs", main),
            ("node_modules/duo/package.json", &manifest),
            ("node_modules/duo/f.mjs", "export function f() {}\n"),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let answer = answer_in(&whole, ".:main.mjs", main.find("f()").expect("a call"));
    assert!(
        !matches!(
            answer.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
        ),
        "{answer:?}"
    );
    let packages = [
        (".", temp.path().to_path_buf()),
        ("node_modules/duo", temp.path().join("node_modules/duo")),
    ]
    .into_iter()
    .filter_map(|(name, root)| {
        let graph = package_graph_of(&root).ok()?;
        Some((name.to_string(), root, graph))
    })
    .collect::<Vec<_>>();
    let graphs = named(&packages);
    if let Ok(stitched) = stitch(&graphs, &tree_of(&packages)) {
        let stitched = stitched_portable(&stitched, &graphs);
        let answer = answer_in(&stitched, ".:main.mjs", main.find("f()").expect("a call"));
        assert!(
            !matches!(
                answer.claim,
                EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..) | EdgeClaim::Complete
            ),
            "{answer:?}"
        );
    }
}

#[test]
fn the_stitch_refuses_a_graph_its_budget_cut_short() {
    let temp = tempfile::tempdir().expect("tempdir");
    stage(temp.path());
    let packages = fixture_graphs(temp.path()).expect("package graphs");
    let tree = tree_of(&packages);

    // 1. BudgetExceeded with recorded events.
    let mut with_events = packages.clone();
    with_events[1].2.budget.status = PointsToBudgetStatus::BudgetExceeded;
    with_events[1].2.budget.events = vec!["iterations".to_string()];
    assert_eq!(
        stitch(&named(&with_events), &tree),
        Err(StitchError::BudgetExceeded {
            package: "node_modules/liba".to_string(),
            events: vec!["iterations".to_string()],
        })
    );

    // 2. BudgetExceeded even when events are empty.
    let mut empty_events = packages.clone();
    empty_events[1].2.budget.status = PointsToBudgetStatus::BudgetExceeded;
    empty_events[1].2.budget.events.clear();
    assert_eq!(
        stitch(&named(&empty_events), &tree),
        Err(StitchError::BudgetExceeded {
            package: "node_modules/liba".to_string(),
            events: Vec::new(),
        })
    );

    // 3. WithinBudget status with non-empty budget events must also be refused.
    let mut events_only = packages;
    events_only[1].2.budget.status = PointsToBudgetStatus::WithinBudget;
    events_only[1].2.budget.events = vec!["indirection_depth".to_string()];
    assert_eq!(
        stitch(&named(&events_only), &tree),
        Err(StitchError::BudgetExceeded {
            package: "node_modules/liba".to_string(),
            events: vec!["indirection_depth".to_string()],
        })
    );
}

#[test]
fn the_stitch_refuses_union_budget_exceeded_and_invalid_boundaries() {
    let temp = tempfile::tempdir().expect("tempdir");
    stage(temp.path());
    let packages = fixture_graphs(temp.path()).expect("package graphs");
    let tree = tree_of(&packages);

    // Tight union solver budget must surface StitchError::UnionBudgetExceeded.
    let mut tiny = SolverBudget::default();
    tiny.points_to.max_steps = 1;
    let err = stitch_with_budget_and_timings(&named(&packages), &tree, &tiny)
        .expect_err("tiny budget must fail union solve");
    assert!(
        matches!(err, StitchError::UnionBudgetExceeded { ref events } if !events.is_empty()),
        "expected UnionBudgetExceeded with reasons, got {err:?}"
    );

    // Out-of-bounds node indices in functions, callsites, and TsFileBoundary
    // must return InvalidBoundary rather than panicking.
    for mutate in [
        (|g: &mut TsPackageGraph| {
            g.functions[0].node = u32::MAX;
        }) as fn(&mut TsPackageGraph),
        |g| {
            g.callsites[0].caller = u32::MAX;
        },
        |g| {
            g.callsites[0].node = u32::MAX;
        },
        |g| {
            g.boundary.language.files[0].functions[0].node = u32::MAX;
        },
        |g| {
            g.boundary.language.files[0].callsites[0].node = u32::MAX;
        },
    ] {
        let mut bad = packages.clone();
        mutate(&mut bad[0].2);
        let err = stitch(&named(&bad), &tree).expect_err("out-of-bounds node must fail");
        assert!(
            matches!(err, StitchError::InvalidBoundary { .. }),
            "expected InvalidBoundary, got {err:?}"
        );
    }

    // Duplicate function and callsite spans in a file boundary are handled
    // conservatively and deterministically without panicking or over-claiming.
    let whole = whole_program_answers(temp.path());
    let mut dup_span = packages;
    if let Some(first_fn) = dup_span[0].2.boundary.language.files[0]
        .functions
        .first()
        .cloned()
    {
        dup_span[0].2.boundary.language.files[0]
            .functions
            .push(first_fn);
    }
    if let Some(first_site) = dup_span[0].2.boundary.language.files[0]
        .callsites
        .first()
        .cloned()
    {
        dup_span[0].2.boundary.language.files[0]
            .callsites
            .push(first_site);
    }
    let dup_named = named(&dup_span);
    let stitched = stitch(&dup_named, &tree).expect("duplicate spans must not panic");
    let stitched_repeat =
        stitch(&dup_named, &tree).expect("repeated duplicate spans stitch must succeed");
    assert_eq!(stitched.sites.len(), whole.len());
    assert_eq!(
        stitched.sites, stitched_repeat.sites,
        "duplicate spans must stitch deterministically"
    );
    let portable = stitched_portable(&stitched, &dup_named);
    assert_no_stronger(&whole, &portable);
}

#[test]
fn check_no_stronger_rejects_exact_to_complete_assumption_drop() {
    let mut whole = BTreeMap::new();
    let mut stitched = BTreeMap::new();
    let target = BTreeSet::from(["node_modules/a:index.js@0..10#f".to_string()]);
    whole.insert(
        ".:index.js@0..3".to_string(),
        PortableAnswer::new(
            PointsToStatus::Present,
            EdgeClaim::Exact(vec![Assumption::NoOutsideFieldWrite]),
            target.clone(),
        ),
    );
    stitched.insert(
        ".:index.js@0..3".to_string(),
        PortableAnswer::new(PointsToStatus::Present, EdgeClaim::Complete, target),
    );
    let err = check_no_stronger(&whole, &stitched)
        .expect_err("Exact -> Complete drops assumptions and must be rejected");
    assert!(err.contains("Complete"), "{err}");
}

#[test]
fn the_stitch_refuses_two_graphs_of_one_package() {
    let temp = tempfile::tempdir().expect("tempdir");
    stage(temp.path());
    let packages = fixture_graphs(temp.path()).expect("package graphs");
    let tree = tree_of(&packages);
    let mut graphs = named(&packages);
    graphs.push(graphs[1]);
    assert_eq!(
        stitch(&graphs, &tree),
        Err(StitchError::DuplicatePackage(
            "node_modules/liba".to_string()
        ))
    );
}

#[test]
fn the_stitch_reports_the_imports_it_cannot_link() {
    let temp = tempfile::tempdir().expect("tempdir");
    stage(temp.path());
    let packages = fixture_graphs(temp.path()).expect("package graphs");
    let tree = tree_of(&packages);
    let graphs = named(&packages);

    let alone = stitch(&graphs, &Tree::default()).expect("stitch");
    let mut reasons = alone
        .open_imports
        .iter()
        .map(|open| (open.package.as_str(), open.specifier.as_str(), open.reason))
        .collect::<Vec<_>>();
    reasons.dedup();
    assert_eq!(
        reasons,
        [
            (".", "liba", "unlinked_import"),
            (".", "libb", "unlinked_import"),
            ("node_modules/libb", "liba", "unlinked_import"),
        ]
    );

    let without_liba = [graphs[0], graphs[2]];
    let missing = stitch(&without_liba, &tree).expect("stitch");
    assert!(
        missing
            .open_imports
            .iter()
            .filter(|open| open.specifier == "liba")
            .all(|open| open.reason == "missing_package_graph")
    );
    assert!(
        missing
            .open_imports
            .iter()
            .any(|open| open.specifier == "liba")
    );
}

/// The stitched trees of the JS/TS analysis benchmark. Ignored, so a normal
/// `cargo test` never runs it; `tests/js-analysis-bench/report.py` runs it by
/// its exact filter path, with `POLINT_JS_BENCH_TREE_MANIFEST` naming a file
/// of `<tree>\t<output directory>` lines.
///
/// For each tree it writes `graphs/<n>.json`, the package graph of each
/// package analysed alone, and `answers.json`: the answer at every call site
/// of the tree analysed whole and of the stored graphs stitched, the imports
/// the stitch left open, and the wall time of each step. The stitch reads the
/// graphs back from their stored text, as a reader of stored graphs does.
#[test]
#[ignore = "JS/TS benchmark trees: run explicitly with POLINT_JS_BENCH_TREE_MANIFEST set"]
fn stitch_js_bench_trees() {
    let manifest = std::env::var_os("POLINT_JS_BENCH_TREE_MANIFEST")
        .expect("POLINT_JS_BENCH_TREE_MANIFEST names the manifest; it is required");
    let manifest = std::fs::read_to_string(manifest).expect("read manifest");
    for line in manifest.lines().filter(|line| !line.trim().is_empty()) {
        let (tree, out) = line.split_once('\t').expect("<tree>\\t<output directory>");
        let (tree, out) = (Path::new(tree), Path::new(out));
        std::fs::create_dir_all(out.join("graphs")).expect("create output directory");

        let started = std::time::Instant::now();
        let whole = whole_program_answers(tree);
        let whole_ms = started.elapsed().as_millis();

        let mut packages = Vec::new();
        for (index, (name, root)) in package_roots(tree).into_iter().enumerate() {
            let started = std::time::Instant::now();
            let graph = package_graph_of(&root).expect("package graph");
            let build_ms = started.elapsed().as_millis();
            let file = out.join("graphs").join(format!("{index}.json"));
            let text = serde_json::to_string(&graph).expect("serialize package graph");
            std::fs::write(&file, text).expect("write package graph");
            packages.push((name, root, file, build_ms));
        }

        let started = std::time::Instant::now();
        let stored = packages
            .iter()
            .map(|(name, root, file, _)| {
                let text = std::fs::read_to_string(file).expect("read package graph");
                let graph = serde_json::from_str(&text).expect("parse package graph");
                (name.clone(), root.clone(), graph)
            })
            .collect::<Vec<(String, PathBuf, TsPackageGraph)>>();
        let graphs = named(&stored);
        let stitched = stitch(&graphs, &tree_of(&stored)).expect("stitch");
        let stitch_ms = started.elapsed().as_millis();
        let answers = stitched_portable(&stitched, &graphs);

        let as_json = |answers: &BTreeMap<String, PortableAnswer>| {
            answers
                .iter()
                .map(|(site, answer)| {
                    let value = serde_json::json!({
                        "claim": answer.legacy_claim_text(),
                        "targets": answer.targets.iter().cloned().collect::<Vec<_>>(),
                    });
                    (site.clone(), value)
                })
                .collect::<serde_json::Map<_, _>>()
        };
        let document = serde_json::json!({
            "whole_ms": whole_ms,
            "stitch_ms": stitch_ms,
            "packages": packages
                .iter()
                .map(|(name, root, file, build_ms)| serde_json::json!({
                    "name": name,
                    "root": root
                        .strip_prefix(tree)
                        .expect("a package lies inside its tree")
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/"),
                    "graph": file.file_name().map(|name| name.to_string_lossy()),
                    "build_ms": build_ms,
                }))
                .collect::<Vec<_>>(),
            "open_imports": stitched
                .open_imports
                .iter()
                .map(|open| serde_json::json!({
                    "package": open.package,
                    "file": open.file,
                    "specifier": open.specifier,
                    "reason": open.reason,
                }))
                .collect::<Vec<_>>(),
            "whole": as_json(&whole),
            "stitched": as_json(&answers),
        });
        let mut text = serde_json::to_string(&document).expect("serialize answers");
        text.push('\n');
        std::fs::write(out.join("answers.json"), text).expect("write answers");
    }
}

/// A dependency with a factory it calls twice itself, which the program
/// calls too. The dependency's own calls run copies of the factory, in its
/// graph and in the whole program alike; the program's call runs the factory
/// itself, as code outside the dependency does. The stitch answers as the
/// whole program, and each copy's closure calls its own function with its
/// own arguments.
#[test]
fn copies_of_a_factory_stitch_as_the_whole_program() {
    let temp = tempfile::tempdir().expect("tempdir");
    let write = |path: &str, text: &str| {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    };
    write("package.json", r#"{"name":"app"}"#);
    write(
        "main.js",
        "var lib = require(\"copylib\");\nfunction mine() { return 3; }\nlib.wrap(mine)(1);\nlib.run();\n",
    );
    write(
        "node_modules/copylib/package.json",
        r#"{"name":"copylib","version":"1.0.0","main":"index.js"}"#,
    );
    write(
        "node_modules/copylib/index.js",
        "function wrap(fn) { return function wrapped(value) { return fn(value); }; }\n\
         function one() { return 1; }\nfunction two() { return 2; }\n\
         var useOne = wrap(function takeOne(first) { return first(); });\n\
         var useTwo = wrap(function takeTwo(second) { return second(); });\n\
         function run() { return useOne(one) + useTwo(two); }\n\
         module.exports = { wrap: wrap, run: run };\n",
    );
    let whole = whole_program_answers(temp.path());
    let stitched = stitched_answers(temp.path()).expect("stitch the package graphs");
    assert_answers_equal(&whole, &stitched);
    // `first()` reaches `one` alone. Outside code may call `wrap` itself, so
    // the site stays open.
    assert!(
        whole.values().any(|answer| {
            answer.targets.len() == 1
                && answer
                    .targets
                    .iter()
                    .next()
                    .is_some_and(|target| target.ends_with("#one"))
        }),
        "{whole:?}"
    );
    assert!(
        !whole.values().any(|answer| answer.targets.len() == 2
            && answer.targets.iter().any(|target| target.ends_with("#one"))
            && answer.targets.iter().any(|target| target.ends_with("#two"))),
        "{whole:?}"
    );
}

fn write_esm_pair(root: &Path, app_source: &str, dep_source: &str) {
    write_files(
        root,
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","type":"module"}"#,
            ),
            ("index.js", app_source),
            (
                "node_modules/a/package.json",
                r#"{"name":"a","version":"1.0.0","type":"module","main":"index.js"}"#,
            ),
            ("node_modules/a/index.js", dep_source),
        ],
    );
}

#[test]
fn strength_guard_rejects_stronger_and_incomparable_claims_and_accepts_controls() {
    let site = ".:index.js@0..5".to_string();
    let t_a = BTreeSet::from(["node_modules/a:index.js@0..10#a".to_string()]);
    let t_b = BTreeSet::from(["node_modules/a:index.js@11..20#b".to_string()]);
    let t_ab = BTreeSet::from([
        "node_modules/a:index.js@0..10#a".to_string(),
        "node_modules/a:index.js@11..20#b".to_string(),
    ]);
    let exact_assump = vec![
        Assumption::NoInwardFlow,
        Assumption::SealedBindings,
        Assumption::WithinBudget,
    ];
    let exact_open_assump = vec![
        Assumption::ExportNotRewritten,
        Assumption::NoOutsideFieldWrite,
        Assumption::PrototypeClosed,
        Assumption::SealedBindings,
        Assumption::WithinBudget,
    ];
    let map = |ans: PortableAnswer| BTreeMap::from([(site.clone(), ans)]);

    // Fabricated invalid promotions / regressions:
    // 1. Open -> ExactOpen (same target)
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Open(Inflow::EscapedObject),
                t_a.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::ExactOpen(exact_open_assump.clone(), Inflow::EscapedObject),
                t_a.clone(),
            )),
        )
        .is_err(),
        "Open -> ExactOpen must be rejected"
    );
    // 2. ExactOpen -> Exact (same target)
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::ExactOpen(exact_open_assump.clone(), Inflow::EscapedObject),
                t_a.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Exact(exact_assump.clone()),
                t_a.clone(),
            )),
        )
        .is_err(),
        "ExactOpen -> Exact must be rejected"
    );
    // 3. Unknown -> Complete
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Unknown,
                EdgeClaim::Unassigned,
                BTreeSet::new(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Complete,
                t_ab.clone(),
            )),
        )
        .is_err(),
        "Unknown -> Complete must be rejected"
    );
    // 4. Omitted prerequisite assumption on Exact and ExactOpen
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Exact(exact_assump.clone()),
                t_a.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Exact(vec![Assumption::SealedBindings, Assumption::WithinBudget]),
                t_a.clone(),
            )),
        )
        .is_err(),
        "omitted assumption on Exact must be rejected"
    );
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::ExactOpen(exact_open_assump.clone(), Inflow::EscapedObject),
                t_a.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::ExactOpen(vec![Assumption::WithinBudget], Inflow::EscapedObject),
                t_a.clone(),
            )),
        )
        .is_err(),
        "omitted assumption on ExactOpen must be rejected"
    );
    // 5. Swapped singleton target
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Exact(exact_assump.clone()),
                t_a.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Exact(exact_assump.clone()),
                t_b,
            )),
        )
        .is_err(),
        "swapped singleton target must be rejected"
    );
    // 6. Narrowed closed set
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Complete,
                t_ab.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Complete,
                t_a.clone(),
            )),
        )
        .is_err(),
        "narrowed closed set must be rejected"
    );
    // 7. Incomparable Open inflows (do not rank by enum order)
    assert!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Open(Inflow::InwardParameter),
                t_a.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Open(Inflow::InwardThis),
                t_a.clone(),
            )),
        )
        .is_err(),
        "incomparable Open inflow must be rejected"
    );

    // Equal controls pass
    let equal_cases = [
        PortableAnswer::new(
            PointsToStatus::Present,
            EdgeClaim::Exact(exact_assump),
            t_a.clone(),
        ),
        PortableAnswer::new(PointsToStatus::Present, EdgeClaim::Complete, t_ab),
        PortableAnswer::new(
            PointsToStatus::Present,
            EdgeClaim::ExactOpen(exact_open_assump.clone(), Inflow::EscapedObject),
            t_a.clone(),
        ),
        PortableAnswer::new(
            PointsToStatus::Present,
            EdgeClaim::Open(Inflow::InwardParameter),
            t_a.clone(),
        ),
        PortableAnswer::new(
            PointsToStatus::Unknown,
            EdgeClaim::Unassigned,
            BTreeSet::new(),
        ),
    ];
    for ans in equal_cases {
        assert_eq!(check_no_stronger(&map(ans.clone()), &map(ans)), Ok(()));
    }
    // Strictly weaker control passes (ExactOpen -> Open with same inflow and subset targets)
    assert_eq!(
        check_no_stronger(
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::ExactOpen(exact_open_assump, Inflow::EscapedObject),
                t_a.clone(),
            )),
            &map(PortableAnswer::new(
                PointsToStatus::Present,
                EdgeClaim::Open(Inflow::EscapedObject),
                t_a,
            )),
        ),
        Ok(())
    );
}

#[test]
fn single_package_round_trip_matches_its_own_sites() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(
        temp.path(),
        &[
            (
                "package.json",
                r#"{"name":"solo","version":"1.0.0","type":"module"}"#,
            ),
            (
                "index.js",
                "function helper() { return 1; }\nexport function run(x) { helper(); x.go(); }\nexport class C { go() {} }\n",
            ),
        ],
    );
    let whole = whole_program_answers(temp.path());
    let graph = package_graph_of(temp.path()).expect("export");
    let json = serde_json::to_string(&graph).expect("serialize");
    let restored: TsPackageGraph = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(restored, graph);
    let graphs = [(".", &restored)];
    let stitched = stitch(&graphs, &Tree::default()).expect("stitch solo");
    assert_answers_equal(&whole, &stitched_portable(&stitched, &graphs));
}

#[test]
fn stitch_does_not_reread_deleted_fixture_sources() {
    let temp = tempfile::tempdir().expect("tempdir");
    stage(temp.path());
    let whole = whole_program_answers(temp.path());
    let packages = fixture_graphs(temp.path()).expect("package graphs");
    let tree = tree_of(&packages);
    // Delete all source files before stitching to prove no hidden reparse occurs.
    for entry in std::fs::read_dir(temp.path()).expect("read dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).expect("remove dir");
        } else {
            std::fs::remove_file(&path).expect("remove file");
        }
    }
    let graphs = named(&packages);
    let stitched = stitch(&graphs, &tree).expect("stitch without sources on disk");
    assert_answers_equal(&whole, &stitched_portable(&stitched, &graphs));
}

fn answer_span<'a>(
    answers: &'a BTreeMap<String, PortableAnswer>,
    file: &str,
    start: usize,
    end: usize,
) -> &'a PortableAnswer {
    let key = format!("{file}@{start}..{end}");
    answers
        .get(&key)
        .unwrap_or_else(|| panic!("no call site at {key}: {answers:?}"))
}

#[test]
fn outside_instance_methods_and_controls_stitch_as_whole_program() {
    // Case 1a: leak + exported class
    for app_source in [
        "function run(x){ x.run(); } leak(run);\n",
        "import \"a\";\nfunction run(x){ x.run(); } leak(run);\n",
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        write_esm_pair(temp.path(), app_source, "export class A { run(){} }\n");
        let whole = whole_program_answers(temp.path());
        let call = answer_in(
            &whole,
            ".:index.js",
            app_source.find("x.run()").expect("x.run()"),
        );
        assert_eq!(call.status, PointsToStatus::Present, "{call:?}");
        assert_eq!(
            call.claim,
            EdgeClaim::Open(Inflow::InwardParameter),
            "{call:?}"
        );
        assert!(
            call.targets
                .iter()
                .any(|t| t.contains("node_modules/a:index.js") && t.ends_with("#A.run")),
            "whole must reach A.run: {call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_answers_equal(&whole, &stitched);
    }

    // Case 1b: partial (exported local class B + foreign class A)
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = "export class B { run(){} }\nfunction run(x){ x.run(); } leak(run);\n";
        write_esm_pair(temp.path(), app, "export class A { run(){} }\n");
        let whole = whole_program_answers(temp.path());
        let call = answer_in(&whole, ".:index.js", app.find("x.run()").expect("x.run()"));
        assert_eq!(
            call.targets.len(),
            2,
            "whole must reach both A.run and B.run: {call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_answers_equal(&whole, &stitched);
    }

    // Case 1c: OutsideValue, OpenResult, InwardThis
    for (app, expected_inflow) in [
        ("export function run(x){ x.run(); }\n", Inflow::OutsideValue),
        (
            "function f(x){ x.run(); } f(unknown());\n",
            Inflow::OpenResult,
        ),
        (
            "function f(x){ x.run(); } function g(){ f(this); } leak(g);\n",
            Inflow::InwardThis,
        ),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        write_esm_pair(temp.path(), app, "export class A { run(){} }\n");
        let whole = whole_program_answers(temp.path());
        let call = answer_in(&whole, ".:index.js", app.find("x.run()").expect("x.run()"));
        assert_eq!(call.status, PointsToStatus::Present, "{call:?}");
        assert_eq!(call.claim, EdgeClaim::Open(expected_inflow), "{call:?}");
        assert!(
            call.targets.iter().any(|t| t.ends_with("#A.run")),
            "whole must reach A.run: {call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_answers_equal(&whole, &stitched);
    }

    // Case 1d: Controls (hidden class, same-named free fn, different method name do NOT contribute;
    // inherited method and prototype assignment DO contribute; multi-method requirement filters)
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = "function run(x){ x.run(); } leak(run);\n";
        let dep = "\
class Hidden { run(){} }
export function run(){}
export class Other { stop(){} }
class Base { run(){} }
export class Sub extends Base {}
export function Proto() {}
Proto.prototype.run = function protoRun() {};
";
        write_esm_pair(temp.path(), app, dep);
        let whole = whole_program_answers(temp.path());
        let call = answer_in(&whole, ".:index.js", app.find("x.run()").expect("x.run()"));
        let proto_start = dep.find("function protoRun() {}").expect("protoRun");
        let proto_suffix = format!(
            "#<polint:anonymous:{proto_start}:{}>",
            proto_start + "function protoRun() {}".len()
        );
        assert!(
            call.targets.iter().any(|t| t.ends_with(&proto_suffix)),
            "{call:?}"
        );
        assert!(
            call.targets.iter().any(|t| t.ends_with("#Base.run")),
            "{call:?}"
        );
        assert_eq!(
            call.targets.len(),
            2,
            "only Base.run and protoRun should contribute: {call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_answers_equal(&whole, &stitched);
    }
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = "function go(x){ x.run(); x.jump(); } leak(go);\n";
        let dep = "\
export class OnlyRun { run(){} }
export class Both { run(){} jump(){} }
";
        write_esm_pair(temp.path(), app, dep);
        let whole = whole_program_answers(temp.path());
        let run_call = answer_in(&whole, ".:index.js", app.find("x.run()").expect("x.run()"));
        let jump_call = answer_in(
            &whole,
            ".:index.js",
            app.find("x.jump()").expect("x.jump()"),
        );
        assert_eq!(
            run_call.targets.len(),
            1,
            "OnlyRun fails requirement: {run_call:?}"
        );
        assert!(
            run_call.targets.iter().any(|t| t.ends_with("#Both.run")),
            "{run_call:?}"
        );
        assert_eq!(jump_call.targets.len(), 1, "{jump_call:?}");
        assert!(
            jump_call.targets.iter().any(|t| t.ends_with("#Both.jump")),
            "{jump_call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_answers_equal(&whole, &stitched);
    }
}

#[test]
fn downstream_callback_through_outside_instance_stitches_as_whole_program() {
    let temp = tempfile::tempdir().expect("tempdir");
    let app = "function run(x){ x.run(function cb(){}); } leak(run);\n";
    let dep = "export class A { run(cb){ cb(); } }\n";
    write_esm_pair(temp.path(), app, dep);
    let whole = whole_program_answers(temp.path());
    let first = answer_in(&whole, ".:index.js", app.find("x.run(").expect("x.run"));
    let second = answer_in(
        &whole,
        "node_modules/a:index.js",
        dep.find("cb()").expect("cb()"),
    );
    assert!(
        first.targets.iter().any(|t| t.ends_with("#A.run")),
        "{first:?}"
    );
    let cb_start = app.find("function cb(){}").expect("cb");
    let cb_prefix = format!(
        ".:index.js@{}..{}#",
        cb_start,
        cb_start + "function cb(){}".len()
    );
    assert!(
        second.targets.iter().any(|t| t.starts_with(&cb_prefix)),
        "{second:?}"
    );
    let stitched = stitched_answers(temp.path()).expect("stitch");
    assert_answers_equal(&whole, &stitched);
}

#[test]
fn empty_callable_set_preserves_present_open_status_at_stitch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let app = "function run(x){ x.run()(); } leak(run);\n";
    let dep = "export class A { run(){ return {}; } }\n";
    write_esm_pair(temp.path(), app, dep);
    let whole = whole_program_answers(temp.path());
    let outer_start = app.find("x.run()()").expect("outer");
    let outer = answer_span(
        &whole,
        ".:index.js",
        outer_start,
        outer_start + "x.run()()".len(),
    );
    assert_eq!(outer.status, PointsToStatus::Present, "{outer:?}");
    assert_eq!(
        outer.claim,
        EdgeClaim::Open(Inflow::InwardParameter),
        "{outer:?}"
    );
    assert!(outer.targets.is_empty(), "{outer:?}");
    let stitched = stitched_answers(temp.path()).expect("stitch");
    assert_answers_equal(&whole, &stitched);
}

#[test]
fn primary_inflow_reason_propagates_across_packages_at_stitch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let app = "function run(x){ x.run(); } leak(run);\n";
    let dep = "export class A { run(){ this.t(); } t(){} }\n";
    write_esm_pair(temp.path(), app, dep);
    let whole = whole_program_answers(temp.path());
    let inner = answer_in(
        &whole,
        "node_modules/a:index.js",
        dep.find("this.t()").expect("this.t()"),
    );
    assert_eq!(inner.status, PointsToStatus::Present, "{inner:?}");
    assert_eq!(
        inner.claim,
        EdgeClaim::Open(Inflow::InwardParameter),
        "{inner:?}"
    );
    assert!(
        inner.targets.iter().any(|t| t.ends_with("#A.t")),
        "{inner:?}"
    );
    let stitched = stitched_answers(temp.path()).expect("stitch");
    assert_answers_equal(&whole, &stitched);
}

#[test]
fn dynamic_write_through_outside_instance_prevents_overstrong_exact_claim_at_stitch() {
    // Positive case: computed write through outside instance A downgrades r.go() from ExactOpen to Open
    let dep = "const r={go(){}}; leak(r); r.go(); export class A { constructor(){ this[0]=r; } }\n";
    let app = "function w(x){ x[0][i]=0; } leak(w);\n";
    {
        let temp = tempfile::tempdir().expect("tempdir");
        write_esm_pair(temp.path(), app, dep);
        let whole = whole_program_answers(temp.path());
        let call = answer_in(
            &whole,
            "node_modules/a:index.js",
            dep.find("r.go()").expect("r.go()"),
        );
        assert_eq!(call.status, PointsToStatus::Present, "{call:?}");
        assert_eq!(
            call.claim,
            EdgeClaim::Open(Inflow::EscapedObject),
            "{call:?}"
        );
        assert_eq!(call.targets.len(), 1, "{call:?}");
        assert!(
            call.targets
                .iter()
                .any(|t| t.starts_with("node_modules/a:index.js@9..15#")),
            "{call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_no_stronger(&whole, &stitched);
        assert_answers_equal(&whole, &stitched);
    }

    // Matching named fields on both sides also downgrades to Open(EscapedObject)
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let named_app = "function w(x){ x.box[i]=0; } leak(w);\n";
        let named_dep =
            "const r={go(){}}; leak(r); r.go(); export class A { constructor(){ this.box=r; } }\n";
        write_esm_pair(temp.path(), named_app, named_dep);
        let whole = whole_program_answers(temp.path());
        let call = answer_in(
            &whole,
            "node_modules/a:index.js",
            named_dep.find("r.go()").expect("r.go()"),
        );
        assert_eq!(
            call.claim,
            EdgeClaim::Open(Inflow::EscapedObject),
            "{call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_no_stronger(&whole, &stitched);
        assert_answers_equal(&whole, &stitched);
    }

    // Controls retain conditional exactness (ExactOpen) on both sides:
    // 1. Removing the store
    // 2. Hiding A
    // 3. Reading a different field
    for (ctrl_app, ctrl_dep) in [
        ("function w(x){ return x[0]; } leak(w);\n", dep),
        (
            app,
            "const r={go(){}}; leak(r); r.go(); class A { constructor(){ this[0]=r; } }\n",
        ),
        (
            "function w(x){ x.other[i]=0; } leak(w);\n",
            "const r={go(){}}; leak(r); r.go(); export class A { constructor(){ this.box=r; } }\n",
        ),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        write_esm_pair(temp.path(), ctrl_app, ctrl_dep);
        let whole = whole_program_answers(temp.path());
        let call = answer_in(
            &whole,
            "node_modules/a:index.js",
            ctrl_dep.find("r.go()").expect("r.go()"),
        );
        assert!(
            matches!(call.claim, EdgeClaim::ExactOpen(_, Inflow::EscapedObject)),
            "control must retain ExactOpen: {call:?}"
        );
        let stitched = stitched_answers(temp.path()).expect("stitch");
        assert_answers_equal(&whole, &stitched);
    }
}

#[test]
fn outside_instance_and_dynamic_write_reach_sdk_call_graph_and_calls_views() {
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::{
        CallEdgePrecision, CallGraph, CallGraphCallee, Calls, EventPattern, ReachQuery,
    };

    // Outside-instance method call: CallGraph::edges surfaces the conservative edge
    // to A.run, and Calls::forbidden_reachable reaches a sink inside A.run from the
    // exported caller.
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = "export function run(x){ x.run(); }\n";
        let dep = "function dangerous(){} export class A { run(){ dangerous(); } }\n";
        write_esm_pair(temp.path(), app, dep);
        let output = run(temp.path());
        let db = &output.db;

        let graph = CallGraph::build(db);
        let run_fn = db
            .functions()
            .iter()
            .find(|f| f.name == "run")
            .expect("run function");
        let a_run = db
            .functions()
            .iter()
            .find(|f| f.name == "A.run")
            .expect("A.run method");
        let matching_edges = graph
            .edges()
            .filter(|edge| {
                edge.caller == run_fn.id && edge.callee == CallGraphCallee::Function(a_run.id)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            matching_edges.len(),
            1,
            "expected one CallGraph edge to A.run"
        );
        assert_eq!(matching_edges[0].precision, CallEdgePrecision::Conservative);
        assert!(
            db.unresolved_calls().iter().any(|u| u.caller == run_fn.id),
            "open call site must also appear in unresolved_calls"
        );

        let calls = Calls::build(db);
        let violations =
            calls.forbidden_reachable(ReachQuery::new(EventPattern::call("dangerous")));
        assert!(
            !violations.is_empty(),
            "Calls::forbidden_reachable must reach dangerous() through the conservative A.run edge"
        );
        // Verify a violation actually traverses the cross-package conservative
        // edge from root `run` (in `index.js`) through `A.run` to `dangerous`
        // (depth 2), not merely the direct depth-1 `A.run -> dangerous` edge.
        let traverses_outside_edge = violations.iter().any(|violation| {
            let has_root = violation
                .evidence()
                .iter()
                .any(|(label, value)| label == "root" && value == "run");
            let has_path = violation
                .evidence()
                .iter()
                .any(|(label, value)| label == "path" && value == "run -> A.run -> dangerous");
            let has_depth = violation
                .evidence()
                .iter()
                .any(|(label, value)| label == "depth" && value == "2");
            has_root
                && has_path
                && has_depth
                && violation.precision() == crate::sdk::policy::PolicyPrecision::Conservative
        });
        assert!(
            traverses_outside_edge,
            "expected conservative depth-2 violation with root=run and path='run -> A.run -> dangerous', got {violations:?}"
        );
    }

    // Dynamic write through an outside-constructed instance: the receiver call site
    // is downgraded to Conservative in CallGraph::edges (never Exact) and kept open.
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = "function w(x){ x[0][i]=0; } leak(w);\n";
        let dep =
            "const r={go(){}}; leak(r); r.go(); export class A { constructor(){ this[0]=r; } }\n";
        write_esm_pair(temp.path(), app, dep);
        let output = run(temp.path());
        let db = &output.db;

        let graph = CallGraph::build(db);
        let dep_file = db
            .files()
            .iter()
            .find(|f| f.relative_path == "node_modules/a/index.js")
            .expect("dep file");
        let r_go_offset = u32::try_from(dep.find("r.go()").expect("r.go()")).expect("offset fits");
        let r_go_edges = graph
            .edges()
            .filter(|edge| edge.file == dep_file.id && edge.span.start_byte == r_go_offset)
            .collect::<Vec<_>>();
        assert!(
            !r_go_edges.is_empty(),
            "r.go() must still produce a conservative target edge"
        );
        assert!(
            r_go_edges
                .iter()
                .all(|edge| edge.precision == CallEdgePrecision::Conservative),
            "dynamic write must prevent Exact claim in CallGraph::edges: {r_go_edges:?}"
        );
        assert!(
            db.unresolved_calls().iter().any(|u| {
                db.call_sites().iter().any(|site| {
                    site.id == u.site
                        && site.file == dep_file.id
                        && site.span.start_byte == r_go_offset
                })
            }),
            "dynamic write must keep r.go() open in unresolved_calls"
        );
    }
}

struct ConfiguredTreeRun {
    selection: SelectionOutput,
    whole: BTreeMap<String, PortableAnswer>,
    stitched: BTreeMap<String, PortableAnswer>,
    whole_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    package_diagnostics: Vec<(String, Vec<crate::diagnostics::Diagnostic>)>,
    open_imports: Vec<OpenImport>,
    graphs: Vec<(String, PathBuf, TsPackageGraph)>,
    selection_ms: u128,
    whole_ms: u128,
    packages_ms: u128,
    deserialize_ms: u128,
    link_ms: u128,
    stitch_ms: u128,
    stitch_timings: StitchTimings,
    graph_bytes: usize,
}

fn run_configured_tree(
    root: &Path,
    seeds: &[SelectionRoot],
    config: &TsResolverConfig,
) -> ConfiguredTreeRun {
    let plan = AnalysisPlan::from_capability_names_for_test(REFINED);

    // Production multi-package entry-driven selection, per-package build, and linking.
    let build = build_selected_package_graphs(root, seeds, config, &plan, false)
        .expect("build selected package graphs");
    let selection = build.selection;
    assert!(
        !selection.whole_source_files.is_empty(),
        "selection must produce at least one source file"
    );

    // Whole file set must equal the disjoint union of package source files.
    let mut union_files = Vec::new();
    for pkg in &selection.packages {
        for rel in &pkg.source_files {
            let full = if pkg.name == "." {
                rel.clone()
            } else {
                format!("{}/{rel}", pkg.name)
            };
            union_files.push(full);
        }
    }
    let unique_union: BTreeSet<_> = union_files.iter().cloned().collect();
    assert_eq!(
        union_files.len(),
        unique_union.len(),
        "package file partitions must be disjoint"
    );
    let expected_whole: BTreeSet<_> = selection.whole_source_files.iter().cloned().collect();
    assert_eq!(
        unique_union, expected_whole,
        "whole source files must equal disjoint union of package source files"
    );

    // Whole-program run over the exact selected paths.
    let started = std::time::Instant::now();
    let mut whole_loaded = load_config(&selection.root).expect("whole config loads");
    whole_loaded.respect_gitignore = false;
    let whole_out = AnalysisKernel::run_with_explicit_files(
        KernelInput {
            loaded: &whole_loaded,
            cache: &Cache::new("", false),
            config_digest: "config",
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        },
        &selection.whole_source_files,
        config.clone(),
        false,
    )
    .expect("whole explicit kernel run");
    let loaded_whole_paths: Vec<String> = whole_out
        .output
        .db
        .files()
        .iter()
        .map(|f| f.relative_path.clone())
        .collect();
    assert_eq!(
        loaded_whole_paths, selection.whole_source_files,
        "whole kernel must load exact selected source set"
    );
    let whole = whole_program_answers_from_db(&whole_out.output.db);
    let whole_ms = started.elapsed().as_millis();

    // Verify JSON and production PLPG binary round-trip plus partial-selection
    // content digest on every built package graph.
    let mut graphs = Vec::with_capacity(build.packages.len());
    let mut package_diagnostics = Vec::with_capacity(build.packages.len());
    let mut graph_bytes = 0usize;
    let mut deserialize_ms = 0u128;
    for pkg in build.packages {
        assert!(
            pkg.graph.identity.content.starts_with("files:"),
            "partial selection must use selected-files content digest: {}",
            pkg.graph.identity.content
        );
        let json = serde_json::to_string(&pkg.graph).expect("serialize package graph");
        let restored_json: TsPackageGraph =
            serde_json::from_str(&json).expect("deserialize package graph");
        assert_eq!(restored_json, pkg.graph);

        let key = pkg.graph.identity.key();
        let encoded =
            crate::ts::points_to::package_graph::codec::encode_ts_package_graph(&pkg.graph, &key)
                .expect("encode PLPG package graph");
        graph_bytes += encoded.len();
        let deser_started = std::time::Instant::now();
        let restored =
            crate::ts::points_to::package_graph::codec::decode_and_verify_ts_package_graph(
                &encoded,
                &key,
                Some(&pkg.graph.identity),
                None,
                None,
            )
            .expect("decode and verify PLPG package graph");
        deserialize_ms += deser_started.elapsed().as_millis();
        assert_eq!(restored, pkg.graph);
        package_diagnostics.push((pkg.name.clone(), pkg.diagnostics));
        graphs.push((pkg.name, pkg.root, restored));
    }

    let stitch_started = std::time::Instant::now();
    let named_graphs = named(&graphs);
    let (stitched_raw, stitch_timings) =
        stitch_with_timings(&named_graphs, &build.tree).expect("stitch configured tree");
    let stitched = stitched_portable(&stitched_raw, &named_graphs);
    let stitch_ms = stitch_started.elapsed().as_millis();

    ConfiguredTreeRun {
        selection,
        whole,
        stitched,
        whole_diagnostics: whole_out.output.diagnostics,
        package_diagnostics,
        open_imports: stitched_raw.open_imports,
        graphs,
        selection_ms: build.selection_ms,
        whole_ms,
        packages_ms: build.packages_ms,
        deserialize_ms,
        link_ms: build.link_ms,
        stitch_ms,
        stitch_timings,
        graph_bytes,
    }
}

#[test]
fn entry_driven_selection_respects_conditions_modes_cycles_and_excludes_unreferenced_siblings() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write");
    };

    // Root ESM app importing:
    // - `dual` (conditional exports with import/require/custom/main + re-export/dynamic-import cycle + nested subpath with own manifest + unreferenced sibling)
    // - `order` (`default` precedes `import` in exports)
    // - `dual/denied` (not exported in `exports`)
    // - dynamic non-literal import
    // - `dup` and `mid` (two installs of `dup`)
    write(
        "package.json",
        r#"{"name":"app","version":"1.0.0","type":"module"}"#,
    );
    let app_src = r#"
import { entryFn } from "dual";
import { ordered } from "order";
import { a } from "dup";
import { b } from "mid";
import * as denied from "dual/denied";
export function probe(x, name) {
    x.run();
    entryFn();
    ordered();
    a();
    b();
    void denied;
    return import(name);
}
"#;
    write("src/entry.mjs", app_src);

    // Package `dual`:
    // - `import` -> `./alpha-esm.mjs`, `require` -> `./omega-cjs.cjs`, `worker` -> `./worker-branch.mjs`, `main` -> `./legacy-main.js`
    // - `./alpha-esm.mjs` re-exports from `./cycle-b.mjs` which dynamically imports `./alpha-esm.mjs`,
    //   and also reaches `./cjs-bridge.cjs` which calls `require("dual")` (taking require branch -> `./omega-cjs.cjs`)
    //   and `require("dual/sub")` (subpath with its own `sub/package.json` redirect to `./nested-real.cjs`).
    // - `./unreferenced-sibling.mjs` defines `export class Shadow { run(){} }` which must NOT be selected!
    write(
        "node_modules/dual/package.json",
        r#"{
  "name": "dual",
  "version": "1.0.0",
  "main": "./legacy-main.js",
  "exports": {
    ".": {
      "worker": "./worker-branch.mjs",
      "import": "./alpha-esm.mjs",
      "require": "./omega-cjs.cjs"
    },
    "./sub": "./sub/package.json",
    "./sub-entry": "./sub"
  }
}"#,
    );
    write(
        "node_modules/dual/alpha-esm.mjs",
        r#"
export { entryFn } from "./cycle-b.mjs";
import "./cjs-bridge.cjs";
export class ReachableEsm { run() {} }
"#,
    );
    write(
        "node_modules/dual/cycle-b.mjs",
        r#"
export function entryFn() { return import("./alpha-esm.mjs"); }
"#,
    );
    write(
        "node_modules/dual/cjs-bridge.cjs",
        r#"
const fromReq = require("dual");
const sub = require("./sub");
module.exports = { fromReq, sub };
"#,
    );
    write(
        "node_modules/dual/omega-cjs.cjs",
        r#"
class ReachableCjs { run() {} }
module.exports = { ReachableCjs };
"#,
    );
    write(
        "node_modules/dual/worker-branch.mjs",
        r#"
export function entryFn() {}
export class WorkerOnly { run() {} }
"#,
    );
    write(
        "node_modules/dual/legacy-main.js",
        r#"
class LegacyMain { run() {} }
module.exports = { LegacyMain };
"#,
    );
    write(
        "node_modules/dual/sub/package.json",
        r#"{"name":"dual-sub","main":"./nested-real.cjs"}"#,
    );
    write(
        "node_modules/dual/sub/nested-real.cjs",
        r#"
class SubTarget { run() {} }
module.exports = { SubTarget };
"#,
    );
    write(
        "node_modules/dual/unreferenced-sibling.mjs",
        r#"
export class UnreferencedSibling { run() {} }
"#,
    );

    // Package `order`: `default` key precedes `import` key -> `default` wins under key order.
    write(
        "node_modules/order/package.json",
        r#"{
  "name": "order",
  "version": "1.0.0",
  "type": "module",
  "exports": {
    ".": {
      "default": "./first-default.mjs",
      "import": "./second-import.mjs"
    }
  }
}"#,
    );
    write(
        "node_modules/order/first-default.mjs",
        "export function ordered() {}\n",
    );
    write(
        "node_modules/order/second-import.mjs",
        "export function ordered() {} export class WrongOrder { run() {} }\n",
    );

    // Two installs of `dup`: top-level `node_modules/dup` and nested `node_modules/mid/node_modules/dup`.
    write(
        "node_modules/dup/package.json",
        r#"{"name":"dup","version":"1.0.0","type":"module","exports":"./v1.mjs"}"#,
    );
    write("node_modules/dup/v1.mjs", "export function a() {}\n");
    write(
        "node_modules/mid/package.json",
        r#"{"name":"mid","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    write(
        "node_modules/mid/index.mjs",
        r#"import { v2 } from "dup"; export function b() { return v2(); }"#,
    );
    write(
        "node_modules/mid/node_modules/dup/package.json",
        r#"{"name":"dup","version":"2.0.0","type":"module","exports":"./v2.mjs"}"#,
    );
    write(
        "node_modules/mid/node_modules/dup/v2.mjs",
        "export function v2() {}\n",
    );

    // 1. Node profile: selects alpha-esm, cycle-b, cjs-bridge, omega-cjs (via require),
    //    sub/nested-real.cjs (via nested manifest), order/first-default.mjs (`default` precedes `import`),
    //    and both installs of `dup`. Excludes legacy-main, worker-branch, unreferenced-sibling, second-import.
    let node_cfg = TsResolverConfig::Configured(TsLoaderProfile::node());
    let node_run = run_configured_tree(
        root,
        &[SelectionRoot::File("src/entry.mjs".to_string())],
        &node_cfg,
    );
    assert_no_stronger(&node_run.whole, &node_run.stitched);
    assert_answers_equal(&node_run.whole, &node_run.stitched);

    let expected_node_files: Vec<String> = vec![
        "node_modules/dual/alpha-esm.mjs".into(),
        "node_modules/dual/cjs-bridge.cjs".into(),
        "node_modules/dual/cycle-b.mjs".into(),
        "node_modules/dual/omega-cjs.cjs".into(),
        "node_modules/dual/sub/nested-real.cjs".into(),
        "node_modules/dup/v1.mjs".into(),
        "node_modules/mid/index.mjs".into(),
        "node_modules/mid/node_modules/dup/v2.mjs".into(),
        "node_modules/order/first-default.mjs".into(),
        "src/entry.mjs".into(),
    ];
    assert_eq!(node_run.selection.whole_source_files, expected_node_files);

    // Check exact package owners (`install_of`), including two distinct installs of `dup`.
    let pkg_map: BTreeMap<&str, &[String]> = node_run
        .selection
        .packages
        .iter()
        .map(|p| (p.name.as_str(), p.source_files.as_slice()))
        .collect();
    assert_eq!(pkg_map["."], &["src/entry.mjs"]);
    assert_eq!(
        pkg_map["node_modules/dual"],
        &[
            "alpha-esm.mjs",
            "cjs-bridge.cjs",
            "cycle-b.mjs",
            "omega-cjs.cjs",
            "sub/nested-real.cjs",
        ]
    );
    assert_eq!(pkg_map["node_modules/dup"], &["v1.mjs"]);
    assert_eq!(pkg_map["node_modules/mid"], &["index.mjs"]);
    assert_eq!(pkg_map["node_modules/mid/node_modules/dup"], &["v2.mjs"]);
    assert_eq!(pkg_map["node_modules/order"], &["first-default.mjs"]);

    // Denied subpath and unresolved dynamic expression are recorded as open issues.
    assert!(node_run.selection.issues.iter().any(|issue| {
        issue.specifier == "dual/denied"
            && matches!(issue.reason, SelectionOpenReason::ResolverError(_))
    }));
    assert!(node_run.selection.issues.iter().any(|issue| {
        issue.reason == SelectionOpenReason::DynamicExpression
            && issue.syntax == ImportSyntax::DynamicImport
    }));

    // Unreferenced sibling must NOT offer a method to `x.run()`, whereas ReachableEsm does.
    let probe_call = answer_in(
        &node_run.whole,
        ".:src/entry.mjs",
        app_src.find("x.run()").expect("x.run()"),
    );
    assert!(
        probe_call
            .targets
            .iter()
            .any(|t| t.ends_with("#ReachableEsm.run")),
        "reachable method must appear: {probe_call:?}"
    );
    assert!(
        probe_call
            .targets
            .iter()
            .all(|t| !t.contains("unreferenced-sibling")
                && !t.contains("legacy-main")
                && !t.contains("worker-branch")
                && !t.contains("second-import")),
        "unselected files must not contribute methods: {probe_call:?}"
    );
    // Verify that ordinary full discovery (without entry selection) WOULD have included the sibling!
    let full_whole = whole_program_answers(root);
    let full_probe = answer_in(
        &full_whole,
        ".:src/entry.mjs",
        app_src.find("x.run()").expect("x.run()"),
    );
    assert!(
        full_probe
            .targets
            .iter()
            .any(|t| t.contains("unreferenced-sibling")),
        "control: full discovery includes the unreferenced sibling: {full_probe:?}"
    );

    // 2. Switching condition set (`["worker", "default"]`) changes the chosen path,
    //    recorded `EntryConfig.conditions`, and content hash!
    let worker_cfg =
        TsResolverConfig::Configured(TsLoaderProfile::with_conditions(&["worker", "default"]));
    let worker_run = run_configured_tree(
        root,
        &[SelectionRoot::File("src/entry.mjs".to_string())],
        &worker_cfg,
    );
    assert_no_stronger(&worker_run.whole, &worker_run.stitched);
    assert_answers_equal(&worker_run.whole, &worker_run.stitched);
    assert!(
        worker_run
            .selection
            .whole_source_files
            .contains(&"node_modules/dual/worker-branch.mjs".to_string())
    );
    assert!(
        !worker_run
            .selection
            .whole_source_files
            .contains(&"node_modules/dual/alpha-esm.mjs".to_string())
    );
    let dual_node_graph = node_run
        .graphs
        .iter()
        .find(|(n, _, _)| n == "node_modules/dual")
        .map(|(_, _, g)| g)
        .expect("dual node graph");
    let dual_worker_graph = worker_run
        .graphs
        .iter()
        .find(|(n, _, _)| n == "node_modules/dual")
        .map(|(_, _, g)| g)
        .expect("dual worker graph");
    assert_eq!(
        dual_node_graph.identity.entry.conditions,
        vec!["import", "require", "node", "default"]
    );
    assert_eq!(
        dual_worker_graph.identity.entry.conditions,
        vec!["import", "require", "worker", "default"]
    );
    assert_ne!(
        dual_node_graph.identity.content, dual_worker_graph.identity.content,
        "different subsets must have distinct content hashes"
    );

    // 3. Unknown-loader (`Conservative`) union follows all viable condition leaves and retains splits.
    let unknown_run = run_configured_tree(
        root,
        &[SelectionRoot::File("src/entry.mjs".to_string())],
        &TsResolverConfig::Conservative,
    );
    assert_no_stronger(&unknown_run.whole, &unknown_run.stitched);
    assert_answers_equal(&unknown_run.whole, &unknown_run.stitched);
    assert!(
        !unknown_run.selection.split_requests.is_empty(),
        "conservative selection must retain split requests"
    );
    assert!(
        unknown_run
            .selection
            .whole_source_files
            .contains(&"node_modules/dual/worker-branch.mjs".to_string())
            && unknown_run
                .selection
                .whole_source_files
                .contains(&"node_modules/dual/alpha-esm.mjs".to_string()),
        "conservative selection must include all viable conditional branches: {:?}",
        unknown_run.selection.whole_source_files
    );

    // 4. PackageEntry seed resolves via `exports` before `main` and honors requested mode.
    let dual_root = root.join("node_modules/dual");
    let esm_seed = select_from_entries(
        &dual_root,
        &[SelectionRoot::PackageEntry {
            subpath: None,
            syntax: ImportSyntax::Import,
        }],
        &node_cfg,
    )
    .expect("package entry import seed");
    assert!(
        esm_seed
            .whole_source_files
            .contains(&"alpha-esm.mjs".to_string())
            && !esm_seed
                .whole_source_files
                .contains(&"legacy-main.js".to_string()),
        "PackageEntry import seed must follow exports before main: {:?}",
        esm_seed.whole_source_files
    );
    let cjs_seed = select_from_entries(
        &dual_root,
        &[SelectionRoot::PackageEntry {
            subpath: None,
            syntax: ImportSyntax::Require,
        }],
        &node_cfg,
    )
    .expect("package entry require seed");
    assert_eq!(cjs_seed.whole_source_files, vec!["omega-cjs.cjs"]);
}

#[test]
fn dynamic_import_in_non_esm_joins_require_under_conservative_and_import_only_under_configured() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write");
    };
    write("package.json", r#"{"name":"app","version":"1.0.0"}"#);
    write(
        "node_modules/dual/package.json",
        r#"{
  "name": "dual",
  "version": "1.0.0",
  "exports": {
    ".": {
      "import": "./esm.mjs",
      "require": "./cjs.cjs"
    }
  }
}"#,
    );
    write("node_modules/dual/esm.mjs", "export function go() {}\n");
    write(
        "node_modules/dual/cjs.cjs",
        "exports.go = function go() {};\n",
    );
    let main_src = "export async function load() { const m = await import('dual'); m.go(); }\n";
    write("src/main.ts", main_src);

    // Default Conservative resolver joins both import and require targets for
    // dynamic import in a non-ESM `.ts` file (preserving CJS transpile safety).
    let conservative = select_from_entries(
        root,
        &[SelectionRoot::File("src/main.ts".to_string())],
        &TsResolverConfig::Conservative,
    )
    .expect("conservative selection");
    assert!(
        conservative
            .whole_source_files
            .contains(&"node_modules/dual/esm.mjs".to_string())
            && conservative
                .whole_source_files
                .contains(&"node_modules/dual/cjs.cjs".to_string()),
        "conservative dynamic import in non-ESM .ts must join import and require targets: {:?}",
        conservative.whole_source_files
    );
    // Verify DB resolved_imports under Conservative carries both ESM and CJS targets,
    // preventing an exact claim on `m.go()`.
    let conservative_out = run(root);
    let module_paths = conservative_out
        .db
        .module_nodes()
        .iter()
        .filter_map(|node| {
            let file = node.file?;
            let rel = conservative_out.db.file(file)?.relative_path.clone();
            Some((node.id, rel))
        })
        .collect::<BTreeMap<_, _>>();
    let dual_import_ids = conservative_out
        .db
        .imports()
        .iter()
        .filter(|import| import.path == "dual")
        .map(|import| import.id)
        .collect::<BTreeSet<_>>();
    let conservative_targets: BTreeSet<String> = conservative_out
        .db
        .resolved_imports()
        .iter()
        .filter(|ri| dual_import_ids.contains(&ri.import))
        .flat_map(|ri| {
            ri.target_node
                .into_iter()
                .chain(ri.alternatives.iter().copied())
        })
        .filter_map(|node_id| module_paths.get(&node_id).cloned())
        .collect();
    assert_eq!(
        conservative_targets,
        BTreeSet::from([
            "node_modules/dual/cjs.cjs".to_string(),
            "node_modules/dual/esm.mjs".to_string(),
        ]),
        "conservative DB resolved_imports must retain both ESM and CJS targets"
    );
    let whole_conservative = whole_program_answers_from_db(&conservative_out.db);
    let packages_conservative = fixture_graphs(root).expect("conservative package graphs");
    let graphs_conservative = named(&packages_conservative);
    let stitched_raw = stitch(&graphs_conservative, &tree_of(&packages_conservative))
        .expect("conservative stitch");
    assert!(
        stitched_raw
            .open_imports
            .iter()
            .any(|o| o.specifier == "dual" && o.reason == "no_single_target"),
        "conservative dynamic import in non-ESM .ts must report no_single_target split: {:?}",
        stitched_raw.open_imports
    );
    let stitched_conservative = stitched_portable(&stitched_raw, &graphs_conservative);
    assert_answers_equal(&whole_conservative, &stitched_conservative);
    let call_conservative = answer_in(
        &whole_conservative,
        ".:src/main.ts",
        main_src.find("m.go()").expect("m.go()"),
    );
    assert!(
        matches!(call_conservative.claim, EdgeClaim::Open(_)),
        "conservative split dynamic import must remain Open (never Exact): {call_conservative:?}"
    );

    // Configured Node profile resolves dynamic import strictly in import mode.
    let node_cfg = TsResolverConfig::Configured(TsLoaderProfile::node());
    let configured = run_configured_tree(
        root,
        &[SelectionRoot::File("src/main.ts".to_string())],
        &node_cfg,
    );
    assert_eq!(
        configured.selection.whole_source_files,
        vec![
            "node_modules/dual/esm.mjs".to_string(),
            "src/main.ts".to_string()
        ],
        "configured Node profile must follow import-only branch for dynamic import"
    );
    assert_answers_equal(&configured.whole, &configured.stitched);
}

#[test]
fn mixed_import_and_ts_import_equals_select_and_compose_both_targets() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write");
    };
    write("package.json", r#"{"name":"app","version":"1.0.0"}"#);
    write("src/a.ts", "export function alpha() {}\n");
    write(
        "node_modules/b/package.json",
        r#"{"name":"b","version":"1.0.0","main":"index.cjs"}"#,
    );
    write(
        "node_modules/b/index.cjs",
        "function beta() {} module.exports = beta;\n",
    );
    let main_src = "\
import { alpha } from './a';
import beta = require('b');
export function run() {
    alpha();
    beta();
}
";
    write("src/main.ts", main_src);

    let node_cfg = TsResolverConfig::Configured(TsLoaderProfile::node());
    let configured = run_configured_tree(
        root,
        &[SelectionRoot::File("src/main.ts".to_string())],
        &node_cfg,
    );
    assert_eq!(
        configured.selection.whole_source_files,
        vec![
            "node_modules/b/index.cjs".to_string(),
            "src/a.ts".to_string(),
            "src/main.ts".to_string(),
        ],
        "mixed static import and TS import-equals must select both targets"
    );
    assert_answers_equal(&configured.whole, &configured.stitched);
    let beta_call = answer_in(
        &configured.whole,
        ".:src/main.ts",
        main_src.find("beta()").expect("beta()"),
    );
    assert!(
        beta_call
            .targets
            .iter()
            .any(|t| t.contains("node_modules/b:index.cjs") && t.ends_with("#beta")),
        "mixed import-equals call must reach beta(): {beta_call:?}"
    );
}

#[test]
fn entry_selection_works_through_production_rule_check_and_sdk_views() {
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::{CallGraph, CallGraphCallee, SourceFiles};

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write");
    };
    write(
        "package.json",
        r#"{"name":"app","version":"1.0.0","type":"module"}"#,
    );
    write(
        "src/entry.mjs",
        "import { go } from 'dual';\nexport function entry(x) { go(); x.run(); }\n",
    );
    write(
        "node_modules/dual/package.json",
        r#"{
  "name": "dual",
  "version": "1.0.0",
  "exports": {
    ".": {
      "worker": "./worker.mjs",
      "import": "./esm.mjs"
    }
  }
}"#,
    );
    write(
        "node_modules/dual/esm.mjs",
        "export function go() {} export class EsmOnly { run() {} }\n",
    );
    write(
        "node_modules/dual/worker.mjs",
        "export function go() {} export class WorkerOnly { run() {} }\n",
    );
    write(
        "node_modules/dual/unused.mjs",
        "export class UnusedSibling { run() {} }\n",
    );

    let plan = AnalysisPlan::from_capability_names_for_test(REFINED);

    // 1. Default `.polint.toml` without `[languages.ts]` entry settings keeps ordinary full discovery.
    let default_loaded = {
        let mut cfg = load_config(root).expect("default config loads");
        cfg.config.workspace.exclude = vec!["**/.git/**".into()];
        cfg.respect_gitignore = false;
        cfg
    };
    let default_hash = crate::cache::keys::config_hash(&default_loaded);
    let default_out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &default_loaded,
        cache: &Cache::new("", false),
        config_digest: &default_hash,
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("default rule check runs");
    let default_files = SourceFiles::build(&default_out.db)
        .iter()
        .map(|f| f.relative_path.to_string())
        .collect::<BTreeSet<_>>();
    assert!(
        default_files.contains("node_modules/dual/unused.mjs"),
        "no-entry default discovery must stay unchanged: {default_files:?}"
    );

    // 2. Production `.polint.toml` with `[languages.ts] entries + loader = "node"` narrows
    //    `AnalysisKernel::run_for_rule_check` and SDK `SourceFiles` / `CallGraph` views.
    write(
        ".polint.toml",
        "[languages.ts]\nentries = [\"src/entry.mjs\"]\nloader = \"node\"\n",
    );
    let node_loaded = load_config(root).expect("node config loads");
    let node_hash = crate::cache::keys::config_hash(&node_loaded);
    assert_ne!(
        default_hash, node_hash,
        "entry selection config must participate in deterministic config_hash"
    );
    let node_out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &node_loaded,
        cache: &Cache::new("", false),
        config_digest: &node_hash,
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("entry-selected rule check runs");
    let node_files = SourceFiles::build(&node_out.db)
        .iter()
        .map(|f| f.relative_path.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        node_files,
        vec![
            "node_modules/dual/esm.mjs".to_string(),
            "src/entry.mjs".to_string(),
        ]
    );
    let node_graph = CallGraph::build(&node_out.db);
    let callee_names = node_graph
        .edges()
        .filter_map(|edge| match edge.callee {
            CallGraphCallee::Function(id) => node_out
                .db
                .functions()
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.name.to_string()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    assert!(
        callee_names.contains("EsmOnly.run")
            && !callee_names.contains("WorkerOnly.run")
            && !callee_names.contains("UnusedSibling.run"),
        "SDK CallGraph view must reflect entry-selected Node profile: {callee_names:?}"
    );

    // 3. Switching `[languages.ts] conditions = ["worker", "default"]` changes both
    //    `config_hash` and the analyzed branch served by SDK views.
    write(
        ".polint.toml",
        "[languages.ts]\nentries = [\"src/entry.mjs\"]\nconditions = [\"worker\", \"default\"]\n",
    );
    let worker_loaded = load_config(root).expect("worker config loads");
    let worker_hash = crate::cache::keys::config_hash(&worker_loaded);
    assert_ne!(node_hash, worker_hash);
    let worker_out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &worker_loaded,
        cache: &Cache::new("", false),
        config_digest: &worker_hash,
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("worker entry-selected rule check runs");
    let worker_files = SourceFiles::build(&worker_out.db)
        .iter()
        .map(|f| f.relative_path.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        worker_files,
        vec![
            "node_modules/dual/worker.mjs".to_string(),
            "src/entry.mjs".to_string(),
        ]
    );
}

#[test]
fn entry_selection_preserves_non_ts_discovery_honors_excludes_and_surfaces_issues() {
    use crate::analysis_kernel::{AnalysisKernel, KernelInput};
    use crate::analysis_plan::AnalysisPlan;
    use crate::cache::Cache;
    use crate::config::load_config;
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::SourceFiles;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let write = |rel: &str, body: &str| {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(full, body).expect("write");
    };

    write("package.json", r#"{"name":"mixed-app","type":"module"}"#);
    write(
        "node_modules/dual/package.json",
        r#"{"name":"dual","exports":{".":{"node":"./esm.mjs","default":"./fallback.mjs"}}}"#,
    );
    write(
        "node_modules/dual/esm.mjs",
        "export function target() { return 1; }\n",
    );
    write(
        "node_modules/dual/fallback.mjs",
        "export function target() { return 2; }\n",
    );
    write("cmd/main.go", "package main\nfunc main() {}\n");
    write(
        "generated/blocked.mjs",
        "export function gen() { return 3; }\n",
    );
    write(
        "src/unreachable.mjs",
        "export function dead() { return 4; }\n",
    );
    write(
        "src/entry.mjs",
        "import { target } from 'dual';\n\
         import { gen } from '../generated/blocked.mjs';\n\
         import { missing } from './does-not-exist.mjs';\n\
         export function run(dyn) { import(dyn); return target() + gen() + missing(); }\n",
    );
    write(
        ".polint.toml",
        r#"
[workspace]
include = ["**/*"]
exclude = ["**/node_modules/**", "**/generated/**"]

[languages.ts]
entries = ["src/entry.mjs"]
loader = "node"
"#,
    );

    let loaded = load_config(root).expect("load config");
    let plan = AnalysisPlan::from_capability_names_for_test(REFINED);
    let hash = crate::cache::keys::config_hash(&loaded);
    let out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: &hash,
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("mixed workspace run succeeds");

    let files = SourceFiles::build(&out.db)
        .iter()
        .map(|f| f.relative_path.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        files,
        vec![
            "cmd/main.go".to_string(),
            "node_modules/dual/esm.mjs".to_string(),
            "src/entry.mjs".to_string(),
        ],
        "non-TS discovery must remain intact while TS uses entry selection and honors non-node_modules workspace excludes"
    );

    let scope_diags: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.rule_id == "polint/scope")
        .collect();
    assert!(
        scope_diags.iter().any(|d| {
            d.file == "generated/blocked.mjs"
                && d.evidence
                    .iter()
                    .any(|ev| ev.label == "selection_filter" && ev.value == "workspace_exclude")
        }),
        "excluded selected TS file must emit polint/scope diagnostic, got {scope_diags:?}"
    );
    assert!(
        scope_diags.iter().any(|d| {
            d.file == "src/entry.mjs"
                && d.evidence
                    .iter()
                    .any(|ev| ev.label == "selection_issue" && ev.value == "unresolved")
                && d.evidence
                    .iter()
                    .any(|ev| ev.label == "specifier" && ev.value == "./does-not-exist.mjs")
        }),
        "unresolved selection import must emit polint/scope diagnostic, got {scope_diags:?}"
    );
    assert!(
        scope_diags.iter().any(|d| {
            d.file == "src/entry.mjs"
                && d.evidence
                    .iter()
                    .any(|ev| ev.label == "selection_issue" && ev.value == "dynamic_expression")
        }),
        "dynamic expression import must emit polint/scope diagnostic, got {scope_diags:?}"
    );
}

#[test]
fn ts_selection_config_validation_and_defaults() {
    use crate::ts::module_graph::TsLoaderProfile;
    use crate::ts::module_graph::selection::{SelectionRoot, TsSelectionConfig};

    let parse = |toml_body: &str| {
        let table: BTreeMap<String, toml::Value> = toml::from_str(toml_body).expect("valid toml");
        TsSelectionConfig::from_settings(&table)
    };

    let default_cfg = parse("").expect("empty settings valid");
    assert!(!default_cfg.package_graphs);
    assert!(!default_cfg.is_entry_driven());
    assert_eq!(default_cfg.resolver, TsResolverConfig::Conservative);

    let pg_true = parse("package_graphs = true\n").expect("bool true valid");
    assert!(pg_true.package_graphs);
    assert!(!pg_true.is_entry_driven());

    let pg_false = parse("package_graphs = false\n").expect("bool false valid");
    assert!(!pg_false.package_graphs);

    assert!(
        parse("package_graphs = \"true\"\n").is_err(),
        "non-boolean package_graphs must fail"
    );
    assert!(
        parse("package_graphs = 1\n").is_err(),
        "integer package_graphs must fail"
    );

    let named = parse("package_graphs = [\"a\", \"@kit/b\"]\n").expect("a list is valid");
    assert!(named.package_graphs);
    let names = named.packages.expect("the names");
    assert_eq!(names.into_iter().collect::<Vec<_>>(), ["@kit/b", "a"]);
    assert!(
        !parse("package_graphs = []\n")
            .expect("empty")
            .package_graphs
    );
    for wrong in ["a/sub", "@kit", "@kit/b/sub", "./a", "", "@kit/*", "a*"] {
        let error = parse(&format!("package_graphs = [\"{wrong}\"]\n"));
        assert!(error.is_err(), "{wrong} is no name of a package");
    }

    let valid = parse(
        r#"
entries = ["src/a.ts"]
package_entries = [".", "./sub", "import:.", "require:./cjs"]
loader = "without_node"
"#,
    )
    .expect("valid selection settings");
    assert!(valid.is_entry_driven());
    assert_eq!(
        valid.resolver,
        TsResolverConfig::Configured(TsLoaderProfile::without_node())
    );
    assert_eq!(valid.seeds.len(), 5);
    assert!(matches!(valid.seeds[0], SelectionRoot::File(_)));

    assert!(
        parse("loader = \"node\"\nconditions = [\"node\"]\n").is_err(),
        "loader and conditions together must fail"
    );
    assert!(
        parse("loader = \"browser\"\n").is_err(),
        "unknown loader must fail"
    );
    assert!(
        parse("loader = 42\n").is_err(),
        "non-string loader must fail"
    );
    assert!(
        parse("entries = \"src/a.ts\"\n").is_err(),
        "non-array entries must fail"
    );
    assert!(
        parse("entries = [\"\"]\n").is_err(),
        "empty entry string must fail"
    );
    assert!(
        parse("package_entries = [\"import:\"]\n").is_err(),
        "empty package_entries subpath must fail"
    );
    assert!(
        parse("conditions = [\"   \"]\n").is_err(),
        "blank condition must fail"
    );
}

#[test]
fn entry_selection_cache_invalidates_across_entry_and_condition_changes() {
    use crate::analysis_kernel::{AnalysisKernel, KernelInput};
    use crate::analysis_plan::AnalysisPlan;
    use crate::cache::Cache;
    use crate::config::load_config;
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::{CallGraph, CallGraphCallee, Functions, SourceFiles};

    let temp = tempfile::tempdir().expect("tempdir");
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let root = temp.path();
    let write = |rel: &str, body: &str| {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(full, body).expect("write");
    };

    write("package.json", r#"{"name":"cached-app","type":"module"}"#);
    write(
        "node_modules/dual/package.json",
        r#"{"name":"dual","exports":{".":{"node":"./node.mjs","worker":"./worker.mjs","default":"./default.mjs"}}}"#,
    );
    write(
        "node_modules/dual/node.mjs",
        "export function target() { return 1; }\n",
    );
    write(
        "node_modules/dual/worker.mjs",
        "export function target() { return 2; }\n",
    );
    write(
        "node_modules/dual/default.mjs",
        "export function target() { return 3; }\n",
    );
    write(
        "src/entry.mjs",
        "import { target } from 'dual';\nexport function main() { return target(); }\n",
    );
    write("src/alt.mjs", "export function altOnly() { return 9; }\n");

    let cache = Cache::new(cache_dir.path().to_string_lossy().into_owned(), true);
    let plan = AnalysisPlan::from_capability_names_for_test(REFINED);

    let run_once = |toml_cfg: &str| -> (Vec<String>, Vec<String>) {
        write(".polint.toml", toml_cfg);
        let loaded = load_config(root).expect("load config");
        let hash = crate::cache::keys::config_hash(&loaded);
        let out = AnalysisKernel::run_for_rule_check(KernelInput {
            loaded: &loaded,
            cache: &cache,
            config_digest: &hash,
            rule_digest: "rules",
            plan: &plan,
            parallel: false,
        })
        .expect("cached run succeeds");
        let file_by_id: BTreeMap<_, _> = SourceFiles::build(&out.db)
            .iter()
            .map(|f| (f.id, f.relative_path.to_string()))
            .collect();
        let files = file_by_id.values().cloned().collect::<Vec<_>>();
        let fns = Functions::build(&out.db);
        let cg = CallGraph::build(&out.db);
        let targets = cg
            .edges()
            .filter_map(|e| match e.callee {
                CallGraphCallee::Function(id) => fns.iter().find(|f| f.id == id).map(|f| {
                    let path = file_by_id
                        .get(&f.file)
                        .map(String::as_str)
                        .unwrap_or("<missing>");
                    format!("{path}:{}", f.name)
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        (files, targets)
    };

    let (files1, targets1) =
        run_once("[languages.ts]\nentries = [\"src/entry.mjs\"]\nloader = \"node\"\n");
    assert_eq!(
        files1,
        vec![
            "node_modules/dual/node.mjs".to_string(),
            "src/entry.mjs".to_string(),
        ]
    );
    assert!(
        targets1
            .iter()
            .any(|t| t == "node_modules/dual/node.mjs:target"),
        "node run must resolve call edge to node.mjs:target, got {targets1:?}"
    );

    // Re-running with worker conditions against the SAME enabled cache must invalidate
    // and load worker.mjs instead of serving stale node.mjs facts.
    let (files2, targets2) = run_once(
        "[languages.ts]\nentries = [\"src/entry.mjs\"]\nconditions = [\"worker\", \"default\"]\n",
    );
    assert_eq!(
        files2,
        vec![
            "node_modules/dual/worker.mjs".to_string(),
            "src/entry.mjs".to_string(),
        ]
    );
    assert!(
        targets2
            .iter()
            .any(|t| t == "node_modules/dual/worker.mjs:target"),
        "worker run must resolve call edge to worker.mjs:target, got {targets2:?}"
    );

    // Switching entries against the SAME enabled cache must invalidate cleanly.
    let (files3, _) = run_once("[languages.ts]\nentries = [\"src/alt.mjs\"]\nloader = \"node\"\n");
    assert_eq!(files3, vec!["src/alt.mjs".to_string()]);
}

/// Real pinned public trees (`axios` under the Node loader profile and
/// `popular-public-packages` under the without-node profile) prepared by
/// `tests/js-analysis-bench/prepare_composition_trees.py`.
#[test]
#[ignore = "requires prepared public trees via POLINT_COMPOSITION_AXIOS_ROOT and POLINT_COMPOSITION_POPULAR_ROOT"]
fn configured_public_trees_compose() {
    let axios_root = PathBuf::from(
        std::env::var("POLINT_COMPOSITION_AXIOS_ROOT")
            .expect("POLINT_COMPOSITION_AXIOS_ROOT must be set"),
    );
    let popular_root = PathBuf::from(
        std::env::var("POLINT_COMPOSITION_POPULAR_ROOT")
            .expect("POLINT_COMPOSITION_POPULAR_ROOT must be set"),
    );
    assert!(
        axios_root.is_dir(),
        "axios root does not exist: {}",
        axios_root.display()
    );
    assert!(
        popular_root.is_dir(),
        "popular-public-packages root does not exist: {}",
        popular_root.display()
    );

    let paths_sha256 = |paths: &[String]| -> String {
        use sha2::{Digest as _, Sha256};
        let mut hasher = Sha256::new();
        for path in paths {
            hasher.update(path.as_bytes());
            hasher.update(b"\n");
        }
        format!("{:x}", hasher.finalize())
    };

    let summarize = |label: &str, run: &ConfiguredTreeRun| {
        // Legacy report.py convention counts Complete targets in exact and
        // Open/Unassigned targets in conservative; refined_calls serves Complete
        // individual edges as conservative. Report both explicitly.
        let mut legacy_exact = 0usize;
        let mut legacy_conservative = 0usize;
        let mut served_exact = 0usize;
        let mut served_conservative = 0usize;
        let mut complete_targets = 0usize;
        let mut cond_open_sites = 0usize;
        let mut uncond_open_sites = 0usize;
        for answer in run.whole.values() {
            legacy_exact += answer.exact_targets().len();
            legacy_conservative += answer.conservative_targets().len();
            if answer.status == PointsToStatus::Present {
                match answer.claim {
                    EdgeClaim::Exact(_) => {
                        served_exact += answer.targets.len();
                    }
                    EdgeClaim::ExactOpen(_, _) => {
                        served_exact += answer.targets.len();
                        cond_open_sites += 1;
                    }
                    EdgeClaim::Complete => {
                        complete_targets += answer.targets.len();
                        served_conservative += answer.targets.len();
                    }
                    EdgeClaim::Open(_) | EdgeClaim::Unassigned => {
                        served_conservative += answer.targets.len();
                        uncond_open_sites += 1;
                    }
                }
            } else {
                served_conservative += answer.targets.len();
                uncond_open_sites += 1;
            }
        }
        let total_open_sites = cond_open_sites + uncond_open_sites;
        println!(
            "{label}: files={} paths_sha256={} data={} installed_pkgs={} js_pkgs={} sites={} legacy_exact={} legacy_conservative={} served_exact={} served_conservative={} complete_targets={} report_open_sites={} cond_open_sites={} total_open_sites={} open_imports={} selection_ms={} whole_ms={} packages_ms={} deserialize_ms={} link_ms={} stitch_ms={} (restore={} project={} sort_remap={} solve={}) graph_bytes={}",
            run.selection.whole_source_files.len(),
            paths_sha256(&run.selection.whole_source_files),
            run.selection.whole_data_files.len(),
            run.selection.packages.len(),
            run.graphs.len(),
            run.whole.len(),
            legacy_exact,
            legacy_conservative,
            served_exact,
            served_conservative,
            complete_targets,
            uncond_open_sites,
            cond_open_sites,
            total_open_sites,
            run.open_imports.len(),
            run.selection_ms,
            run.whole_ms,
            run.packages_ms,
            run.deserialize_ms,
            run.link_ms,
            run.stitch_ms,
            run.stitch_timings.restore_ms,
            run.stitch_timings.project_ms,
            run.stitch_timings.sort_remap_ms,
            run.stitch_timings.solve_ms,
            run.graph_bytes,
        );
    };

    // CFG dominance pair budgets bound intra-procedural CFG post-dominator
    // construction and do not feed or truncate the points-to solver (whose own
    // budget is checked strictly via WithinBudget + empty budget_reasons on the
    // whole side and StitchError::BudgetExceeded / UnionBudgetExceeded on stitch).
    let is_expected_cfg_dominance_note = |diag: &crate::diagnostics::Diagnostic| {
        diag.rule_id == "polint/resource-budget"
            && diag
                .evidence
                .iter()
                .any(|e| e.label == "budget" && e.value == "cfg_dominance_pairs")
    };
    let assert_clean_diagnostics = |label: &str, run: &ConfiguredTreeRun| {
        let unexpected_whole: Vec<_> = run
            .whole_diagnostics
            .iter()
            .filter(|d| !is_expected_cfg_dominance_note(d))
            .collect();
        assert!(
            unexpected_whole.is_empty(),
            "{label}: unexpected whole diagnostics: {unexpected_whole:?}"
        );
        for (pkg, diags) in &run.package_diagnostics {
            let unexpected: Vec<_> = diags
                .iter()
                .filter(|d| !is_expected_cfg_dominance_note(d))
                .collect();
            assert!(
                unexpected.is_empty(),
                "{label}: unexpected diagnostics in package {pkg}: {unexpected:?}"
            );
        }
    };

    // 1. axios public ESM entry under Node loader profile.
    let axios_run = run_configured_tree(
        &axios_root,
        &[SelectionRoot::PackageEntry {
            subpath: None,
            syntax: ImportSyntax::Import,
        }],
        &TsResolverConfig::Configured(TsLoaderProfile::node()),
    );
    summarize("axios-node", &axios_run);
    assert_clean_diagnostics("axios-node", &axios_run);
    assert!(
        !axios_run.whole.is_empty(),
        "axios answers must not be empty"
    );
    assert!(
        axios_run
            .selection
            .whole_source_files
            .contains(&"index.js".to_string()),
        "axios ESM entry must select index.js"
    );
    assert!(
        !axios_run
            .selection
            .whole_source_files
            .contains(&"dist/node/axios.cjs".to_string()),
        "axios ESM entry must not select dist/node/axios.cjs"
    );
    assert_eq!(
        axios_run.selection.whole_data_files,
        vec!["node_modules/mime-db/db.json".to_string()],
        "axios JSON data input must stay distinct from TS/JS sources"
    );
    assert_eq!(
        axios_run.selection.whole_source_files.len(),
        131,
        "axios selected TS/JS source file count"
    );
    assert_eq!(
        axios_run.selection.packages.len(),
        27,
        "axios selected package count"
    );
    assert_eq!(
        paths_sha256(&axios_run.selection.whole_source_files),
        "a58c4bfc12be4335cbd8560f3373b9f34eb34dec58c36098df6d2d18d45ec7ab",
        "axios sorted selected TS/JS source file set digest"
    );
    assert_eq!(
        axios_run.whole.len(),
        2998,
        "axios selected call site count"
    );
    let axios_destroy = axios_run
        .whole
        .get(".:lib/adapters/http.js@48242..48266")
        .expect("axios http.js destroy witness call site must exist");
    assert_eq!(axios_destroy.status, PointsToStatus::Present);
    assert_eq!(
        axios_destroy.claim,
        EdgeClaim::Open(Inflow::InwardParameter),
        "axios destroy witness must be Open(InwardParameter): {axios_destroy:?}"
    );
    assert_eq!(
        axios_destroy.targets,
        BTreeSet::from([
            "node_modules/agent-base:dist/src/index.js@7583..7669#Agent.destroy".to_string(),
            "node_modules/combined-stream:lib/combined_stream.js@3771..3824#<polint:anonymous:3771:3824>"
                .to_string(),
        ]),
        "axios destroy witness must reach both foreign destroy methods"
    );
    assert_eq!(
        axios_run.open_imports.len(),
        66,
        "axios stitched open_imports count"
    );
    let axios_builtins: BTreeSet<&str> = BTreeSet::from([
        "assert", "crypto", "events", "fs", "http", "http2", "https", "net", "path", "stream",
        "tls", "tty", "url", "util", "zlib",
    ]);
    let axios_refused_tsconfig_pkgs: BTreeSet<&str> = BTreeSet::from([
        "node_modules/call-bind-apply-helpers",
        "node_modules/dunder-proto",
        "node_modules/es-set-tostringtag",
        "node_modules/get-proto",
        "node_modules/gopd",
        "node_modules/has-symbols",
        "node_modules/hasown",
        "node_modules/math-intrinsics",
    ]);
    for open in &axios_run.open_imports {
        let accounted = (open.reason == "unlinked_import"
            && (axios_builtins.contains(open.specifier.as_str())
                || (open.package == "node_modules/debug" && open.specifier == "supports-color")
                || (open.package == "node_modules/mime-db" && open.specifier == "./db.json")))
            || (open.reason == "no_single_target"
                && axios_refused_tsconfig_pkgs.contains(open.package.as_str()));
        assert!(
            accounted,
            "axios unaccounted stitched open_import: {open:?}"
        );
    }
    assert_no_stronger(&axios_run.whole, &axios_run.stitched);
    assert_answers_equal(&axios_run.whole, &axios_run.stitched);
    for issue in &axios_run.selection.issues {
        let accounted = matches!(issue.reason, SelectionOpenReason::Builtin(_))
            || (issue.reason == SelectionOpenReason::Unresolved
                && issue.specifier == "supports-color")
            || matches!(
                &issue.reason,
                SelectionOpenReason::Refused(detail)
                    if detail.contains("tsconfig.json") && detail.contains("@ljharb/tsconfig")
            );
        assert!(accounted, "axios unaccounted selection issue: {issue:?}");
    }

    // 2. popular-public-packages static ESM entry under without-node profile.
    let popular_run = run_configured_tree(
        &popular_root,
        &[SelectionRoot::File("main.js".to_string())],
        &TsResolverConfig::Configured(TsLoaderProfile::without_node()),
    );
    summarize("popular-without-node", &popular_run);
    assert_clean_diagnostics("popular-without-node", &popular_run);
    assert!(
        !popular_run.whole.is_empty(),
        "popular-public-packages answers must not be empty"
    );
    assert!(
        popular_run
            .selection
            .whole_source_files
            .contains(&"main.js".to_string()),
        "popular-public-packages must include main.js"
    );
    let mutation_rel = "node_modules/@tanstack/query-core/build/modern/mutation.js";
    assert!(
        popular_run
            .selection
            .whole_source_files
            .contains(&mutation_rel.to_string()),
        "popular-public-packages must include {mutation_rel}"
    );
    assert_eq!(
        popular_run.selection.whole_source_files.len(),
        2576,
        "popular-public-packages selected TS/JS source file count"
    );
    assert_eq!(
        popular_run.selection.packages.len(),
        119,
        "popular-public-packages selected package count"
    );
    assert!(
        popular_run.selection.issues.is_empty(),
        "popular-public-packages unaccounted selection issues: {:?}",
        popular_run.selection.issues
    );
    assert_eq!(
        paths_sha256(&popular_run.selection.whole_source_files),
        "8d134f9f70fa7bc2e9a28966f1404a26614bb32e9db8bee29402f19cfb43f263",
        "popular-public-packages sorted selected TS/JS source file set digest"
    );
    assert_eq!(
        popular_run.whole.len(),
        14547,
        "popular-public-packages selected call site count"
    );
    assert!(
        popular_run.open_imports.is_empty(),
        "popular-public-packages stitched open imports must be empty: {:?}",
        popular_run.open_imports
    );
    assert_no_stronger(&popular_run.whole, &popular_run.stitched);
    assert_answers_equal(&popular_run.whole, &popular_run.stitched);

    // `createRetryer` returns one literal, so its only `canStart` is the only
    // target of both sites in `@tanstack/query-core/build/modern/mutation.js`.
    // The sites stay open for outside code that writes the field.
    let mutation_src =
        std::fs::read_to_string(popular_root.join(mutation_rel)).expect("read mutation.js");
    let can_start_offsets: Vec<usize> = mutation_src
        .match_indices("canStart()")
        .map(|(idx, _)| {
            // Walk back to the start of the receiver expression on the same line (e.g. `this.#retryer.canStart()`).
            let line_start = mutation_src[..idx].rfind('\n').map_or(0, |n| n + 1);
            let prefix = &mutation_src[line_start..idx];
            prefix
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '#')))
                .map_or(line_start, |p| line_start + p + 1)
        })
        .collect();
    assert_eq!(
        can_start_offsets.len(),
        2,
        "expected two canStart() call sites in mutation.js"
    );
    for offset in can_start_offsets {
        let answer = answer_in(
            &popular_run.whole,
            "node_modules/@tanstack/query-core:build/modern/mutation.js",
            offset,
        );
        assert_eq!(
            answer.status,
            PointsToStatus::Present,
            "canStart() site must have Present status: {answer:?}"
        );
        assert!(
            matches!(answer.claim, EdgeClaim::ExactOpen(_, Inflow::EscapedObject)),
            "canStart() must be exact at an open site: {answer:?}"
        );
        assert_eq!(
            answer.targets,
            BTreeSet::from([
                "node_modules/@tanstack/query-core:build/modern/retryer.js@3272..3325#<polint:anonymous:3272:3325>"
                    .to_string(),
            ]),
            "canStart() must have the exact singleton retryer target"
        );
    }

    // 3. Production kernel-path SDK CallGraph parity (whole == cold == warm) on both public trees.
    let assert_production_sdk_parity =
        |label: &str, tree_root: &Path, ts_section: &str, expected_pkgs: usize| {
            let make_loaded = |package_graphs: bool| -> crate::config::LoadedConfig {
                let raw =
                    format!("[languages.ts]\npackage_graphs = {package_graphs}\n{ts_section}\n");
                let config: crate::config::PolintConfig =
                    toml::from_str(&raw).expect("parse public tree config");
                let mut loaded = crate::config::LoadedConfig::for_isolated_package_unit(tree_root);
                loaded.config = config;
                loaded.missing = false;
                loaded
            };
            let plan = AnalysisPlan::from_capability_names(&["call_graph"]);
            let cache_dir = tempfile::tempdir().expect("temp cache dir");

            let whole_loaded = make_loaded(false);
            let whole_hash = crate::cache::keys::config_hash(&whole_loaded);
            let disabled_cache = crate::cache::Cache::new(cache_dir.path().join("whole"), false);
            let whole_out = AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &whole_loaded,
                cache: &disabled_cache,
                config_digest: &whole_hash,
                rule_digest: "public-tree-sdk-parity",
                plan: &plan,
                parallel: true,
            })
            .expect("whole production check");
            let whole_edges = ordered_sdk_call_graph_edges(&whole_out);
            assert!(
                whole_edges.len() > 1000,
                "{label}: expected >1000 SDK CallGraph edges, got {}",
                whole_edges.len()
            );

            let opt_loaded = make_loaded(true);
            let opt_hash = crate::cache::keys::config_hash(&opt_loaded);
            let enabled_cache =
                crate::cache::Cache::new(cache_dir.path().join("opt/analysis"), true);

            let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
            let _ =
                crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test(
                );
            let cold_out = AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &opt_loaded,
                cache: &enabled_cache,
                config_digest: &opt_hash,
                rule_digest: "public-tree-sdk-parity",
                plan: &plan,
                parallel: true,
            })
            .expect("cold stored production check");
            let cold_stats =
                crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
            let cold_fallbacks =
                crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test(
                );
            assert_eq!(cold_fallbacks, 0, "{label}: cold must not fall back");
            assert_eq!(
                cold_stats.fallbacks, 0,
                "{label}: cold prep fallback: {cold_stats:?}"
            );
            assert_eq!(
                cold_stats.hits, 0,
                "{label}: cold hits must be 0: {cold_stats:?}"
            );
            assert_eq!(
                cold_stats.builds, expected_pkgs,
                "{label}: cold builds mismatch: {cold_stats:?}"
            );
            let cold_edges = ordered_sdk_call_graph_edges(&cold_out);
            assert_eq!(
                cold_edges, whole_edges,
                "{label}: cold production SDK CallGraph edges must equal whole in exact order"
            );

            // Clear outer analysis/layers so warm proves package-graph store reuse alone.
            let _ = std::fs::remove_dir_all(cache_dir.path().join("opt/analysis"));
            let _ = std::fs::remove_dir_all(cache_dir.path().join("opt/layers"));

            let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
            let _ =
                crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test(
                );
            let warm_out = AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &opt_loaded,
                cache: &enabled_cache,
                config_digest: &opt_hash,
                rule_digest: "public-tree-sdk-parity",
                plan: &plan,
                parallel: true,
            })
            .expect("warm stored production check");
            let warm_stats =
                crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
            let warm_fallbacks =
                crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test(
                );
            assert_eq!(warm_fallbacks, 0, "{label}: warm must not fall back");
            assert_eq!(
                warm_stats.fallbacks, 0,
                "{label}: warm prep fallback: {warm_stats:?}"
            );
            assert_eq!(
                warm_stats.builds, 0,
                "{label}: warm must build 0 graphs: {warm_stats:?}"
            );
            assert_eq!(
                warm_stats.hits, expected_pkgs,
                "{label}: warm hits mismatch: {warm_stats:?}"
            );
            let warm_edges = ordered_sdk_call_graph_edges(&warm_out);
            assert_eq!(
                warm_edges, whole_edges,
                "{label}: warm production SDK CallGraph edges must equal whole in exact order"
            );
            eprintln!(
                "PUBLIC_TREE_SDK_PARITY {label}: edges={} cold_builds={} warm_hits={} fallbacks=0",
                whole_edges.len(),
                cold_stats.builds,
                warm_stats.hits
            );
        };

    assert_production_sdk_parity(
        "axios-node",
        &axios_root,
        "package_entries = [\".\"]\nloader = \"node\"",
        27,
    );
    assert_production_sdk_parity(
        "popular-without-node",
        &popular_root,
        "entries = [\"main.js\"]\nconditions = [\"default\"]",
        119,
    );
}

#[test]
fn package_build_ignores_dependency_config_models_extensions_and_sidecars() {
    let clean = tempfile::tempdir().expect("clean tempdir");
    let poisoned = tempfile::tempdir().expect("poisoned tempdir");

    let stage_pair = |root: &Path, poison_dep: bool| {
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("mkdir");
            }
            std::fs::write(full, body).expect("write");
        };
        write(
            "package.json",
            r#"{"name":"app","version":"1.0.0","type":"module"}"#,
        );
        write(
            "src/main.mjs",
            "import { run } from 'untrusted';\nexport function entry() { return run(); }\n",
        );
        write(
            "node_modules/untrusted/package.json",
            r#"{"name":"untrusted","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
        );
        write(
            "node_modules/untrusted/index.mjs",
            "function helper() { return 42; }\nexport function run() { return helper(); }\n",
        );
        if poison_dep {
            // Inert untrusted data that must never configure or trigger host discovery.
            write(
                "node_modules/untrusted/.polint.toml",
                "[workspace\ninvalid toml\n[languages.ts]\ntype_sidecar = true\ntypescript_path = \"/nonexistent/fake-tsc\"\n",
            );
            write(
                "node_modules/untrusted/.polint/models/bad.toml",
                "invalid model = [\n",
            );
            write(
                "node_modules/untrusted/.polint/extensions/fake-ext/Cargo.toml",
                "[package]\nname = \"fake-ext\"\nversion = \"0.1.0\"\n",
            );
            write(
                "node_modules/untrusted/.polint/extensions/fake-ext/src/main.rs",
                "fn main() {}\n",
            );
            write(
                "node_modules/untrusted/go.mod",
                "module example.com/untrusted\ngo 1.25\n",
            );
        }
    };

    stage_pair(clean.path(), false);
    stage_pair(poisoned.path(), true);

    let seeds = [SelectionRoot::File("src/main.mjs".to_string())];
    let cfg = TsResolverConfig::Configured(TsLoaderProfile::node());
    let plan = AnalysisPlan::from_capability_names_for_test(&["call_graph"]);

    let _ = crate::analysis_kernel::package_graphs::take_extension_discovery_roots_for_test();
    let _ =
        crate::analysis_kernel::package_graphs::take_adaptation_model_discovery_roots_for_test();

    let clean_build = build_selected_package_graphs(clean.path(), &seeds, &cfg, &plan, false)
        .expect("clean build");
    let poisoned_build = build_selected_package_graphs(poisoned.path(), &seeds, &cfg, &plan, false)
        .expect("poisoned dependency must never configure its own build");

    let ext_roots =
        crate::analysis_kernel::package_graphs::take_extension_discovery_roots_for_test();
    let model_roots =
        crate::analysis_kernel::package_graphs::take_adaptation_model_discovery_roots_for_test();
    assert!(
        ext_roots.is_empty(),
        "isolated package builds must never probe extension discovery: {ext_roots:?}"
    );
    assert!(
        model_roots.is_empty(),
        "isolated package builds must never probe adaptation model discovery: {model_roots:?}"
    );

    assert_eq!(clean_build.packages.len(), poisoned_build.packages.len());
    for (c, p) in clean_build.packages.iter().zip(&poisoned_build.packages) {
        assert_eq!(c.name, p.name);
        assert_eq!(
            serde_json::to_vec(&c.graph).expect("clean graph json"),
            serde_json::to_vec(&p.graph).expect("poisoned graph json"),
            "graph bytes for `{}` must match clean twin",
            c.name
        );
        assert_eq!(
            c.diagnostics, p.diagnostics,
            "diagnostics for `{}` must match clean twin",
            c.name
        );
    }
    let clean_named: Vec<_> = clean_build
        .packages
        .iter()
        .map(|p| (p.name.as_str(), &p.graph))
        .collect();
    let poisoned_named: Vec<_> = poisoned_build
        .packages
        .iter()
        .map(|p| (p.name.as_str(), &p.graph))
        .collect();
    let clean_stitched = stitch(&clean_named, &clean_build.tree).expect("clean stitch");
    let poisoned_stitched = stitch(&poisoned_named, &poisoned_build.tree).expect("poisoned stitch");
    assert_eq!(clean_stitched, poisoned_stitched);
}

#[test]
fn excluded_file_is_not_opened_descended_into_or_exported_during_entry_walk() {
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::SourceFiles;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let write = |rel: &str, body: &str| {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(full, body).expect("write");
    };

    write("package.json", r#"{"name":"exclude-walk","type":"module"}"#);
    write(
        "src/entry.mjs",
        "import { blocked } from '../generated/blocked.mjs';\nexport function run() { return blocked(); }\n",
    );
    write(
        "generated/blocked.mjs",
        "import { secret } from '../secret/transitive.mjs';\nexport function blocked() { return secret(); }\n",
    );
    write(
        "secret/transitive.mjs",
        "export function secret() { return 1; }\n",
    );
    write(
        ".polint.toml",
        r#"
[workspace]
include = ["**/*"]
exclude = ["**/node_modules/**", "**/generated/**"]

[languages.ts]
entries = ["src/entry.mjs"]
loader = "node"
"#,
    );

    let loaded = load_config(root).expect("load config");
    let plan = AnalysisPlan::from_capability_names_for_test(&["call_graph"]);
    let hash = crate::cache::keys::config_hash(&loaded);
    let out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: &hash,
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("run succeeds");

    let files = SourceFiles::build(&out.db)
        .iter()
        .map(|f| f.relative_path.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        files,
        vec!["src/entry.mjs".to_string()],
        "excluded file and its sole-importer transitive target must not be loaded: {files:?}"
    );

    let exclude_diags: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| {
            d.rule_id == "polint/scope"
                && d.evidence
                    .iter()
                    .any(|e| e.label == "selection_filter" && e.value == "workspace_exclude")
        })
        .collect();
    assert_eq!(
        exclude_diags.len(),
        1,
        "expected exactly one exclude diag: {exclude_diags:?}"
    );
    assert_eq!(exclude_diags[0].file, "generated/blocked.mjs");
}

#[test]
fn loose_node_modules_file_is_omitted_with_scope_note_in_package_graphs_mode() {
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::SourceFiles;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let write = |rel: &str, body: &str| {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(full, body).expect("write");
    };

    write("package.json", r#"{"name":"loose-app","type":"module"}"#);
    write(
        "src/entry.mjs",
        "import { loose } from '../node_modules/loose.mjs';\n\
         import { noManifest } from 'dirpkg/index.mjs';\n\
         export function run() { return loose() + noManifest(); }\n",
    );
    write(
        "node_modules/loose.mjs",
        "export function loose() { return 1; }\n",
    );
    // Real directory package without package.json still has a package directory.
    write(
        "node_modules/dirpkg/index.mjs",
        "export function noManifest() { return 2; }\n",
    );
    write(
        ".polint.toml",
        r#"
[languages.ts]
package_graphs = true
entries = ["src/entry.mjs"]
loader = "node"
"#,
    );

    let loaded = load_config(root).expect("load config");
    let plan = AnalysisPlan::from_capability_names_for_test(&["call_graph"]);
    let hash = crate::cache::keys::config_hash(&loaded);
    let out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: &hash,
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("run succeeds");

    let files = SourceFiles::build(&out.db)
        .iter()
        .map(|f| f.relative_path.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        files,
        vec![
            "node_modules/dirpkg/index.mjs".to_string(),
            "src/entry.mjs".to_string(),
        ],
        "loose node_modules file must be omitted while manifest-less directory package stays selected"
    );
    assert!(
        out.diagnostics.iter().any(|d| {
            d.rule_id == "polint/scope"
                && d.evidence
                    .iter()
                    .any(|e| e.label == "selection_issue" && e.value == "loose_node_modules_file")
        }),
        "expected polint/scope diagnostic for loose node_modules file: {:?}",
        out.diagnostics
    );
}

#[derive(Default)]
struct CountingPackageGraphStore {
    inner: std::sync::Mutex<Option<crate::cache::package_graphs::LocalPackageGraphStore>>,
    gets: std::sync::atomic::AtomicUsize,
    puts: std::sync::atomic::AtomicUsize,
    put_keys: std::sync::Mutex<Vec<crate::analysis_neutral::package_graph::GraphKey>>,
}

impl CountingPackageGraphStore {
    fn new(dir: &Path) -> std::sync::Arc<Self> {
        let local = crate::cache::package_graphs::LocalPackageGraphStore::open_verified(
            dir.to_path_buf(),
            false,
        )
        .expect("verified test store dir");
        std::sync::Arc::new(Self {
            inner: std::sync::Mutex::new(Some(local)),
            gets: std::sync::atomic::AtomicUsize::new(0),
            puts: std::sync::atomic::AtomicUsize::new(0),
            put_keys: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn reset_counts(&self) -> (usize, usize) {
        let gets = self.gets.swap(0, std::sync::atomic::Ordering::SeqCst);
        let puts = self.puts.swap(0, std::sync::atomic::Ordering::SeqCst);
        (gets, puts)
    }

    fn recorded_put_keys(&self) -> Vec<crate::analysis_neutral::package_graph::GraphKey> {
        self.put_keys.lock().expect("lock").clone()
    }
}

impl crate::cache::package_graphs::PackageGraphStore for CountingPackageGraphStore {
    fn get(
        &self,
        key: &crate::analysis_neutral::package_graph::GraphKey,
    ) -> std::io::Result<Option<Vec<u8>>> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let guard = self.inner.lock().expect("lock");
        guard.as_ref().expect("store open").get(key)
    }

    fn put(
        &self,
        key: &crate::analysis_neutral::package_graph::GraphKey,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        self.puts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.put_keys.lock().expect("lock").push(*key);
        let guard = self.inner.lock().expect("lock");
        guard.as_ref().expect("store open").put(key, bytes)
    }
}

type OrderedSdkEdgeTuple = (
    String,
    u32,
    u32,
    String,
    String,
    String,
    u32,
    u32,
    crate::sdk::prelude::CallEdgePrecision,
    crate::sdk::prelude::CallEdgeAlgorithm,
);

fn ordered_sdk_call_graph_edges(
    out: &crate::analysis_kernel::KernelOutput,
) -> Vec<OrderedSdkEdgeTuple> {
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::{CallGraph, CallGraphCallee, Functions};

    let db = &out.db;
    let functions = Functions::build(db);
    let fn_by_id: BTreeMap<_, _> = functions.iter().map(|f| (f.id, f)).collect();
    let graph = CallGraph::build(db);
    let fn_desc = |id: crate::internal_core::FunctionId| -> (String, u32, u32, String) {
        let f = fn_by_id.get(&id).expect("function by id");
        (
            db.path_for(f.file),
            f.span.start_byte,
            f.span.end_byte,
            f.name.to_string(),
        )
    };
    graph
        .edges()
        .map(|edge| {
            let (caller_path, c_start, c_end, caller_name) = fn_desc(edge.caller);
            let target_desc = match edge.callee {
                CallGraphCallee::Function(id) => {
                    let (p, s, e, n) = fn_desc(id);
                    format!("fn:{p}@{s}..{e}#{n}")
                }
                CallGraphCallee::Symbol(sym) => format!("sym:{sym:?}"),
                CallGraphCallee::External(label) => format!("ext:{label}"),
            };
            (
                caller_path,
                c_start,
                c_end,
                caller_name,
                target_desc,
                db.path_for(edge.file),
                edge.span.start_byte,
                edge.span.end_byte,
                edge.precision,
                edge.algorithm,
            )
        })
        .collect()
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(full, body).expect("write");
    }
}

#[test]
fn stored_package_graphs_cold_warm_reuse_and_sdk_view_parity() {
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::{CallEdgePrecision, CallGraph, CallGraphWalk, Functions};

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let store_dir = cache_dir.path().join("package-graphs").join("v1");
    let store = CountingPackageGraphStore::new(&store_dir);

    write_tree(
        root,
        &[
            (
                "package.json",
                r#"{"name":"consumer","version":"1.0.0","type":"module"}"#,
            ),
            (
                "src/main.mjs",
                r#"import { invokeCallback, makeRunner, api, safeApi, Worker } from "helperlib";
import { ping } from "secondlib";

function appCallback() {
  return ping();
}

function patchedStep() {
  return 99;
}

export function runApp() {
  api.step = patchedStep;
  const r = makeRunner(appCallback);
  r();
  invokeCallback(appCallback);
  api.run();
  safeApi.runSafe();
  const w = new Worker();
  return w.work();
}

runApp();
"#,
            ),
            (
                "node_modules/helperlib/package.json",
                r#"{"name":"helperlib","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/helperlib/index.mjs",
                r#"export { invokeCallback } from "./cb.mjs";
export function makeRunner(fn) {
  return function runner() {
    return fn();
  };
}
function origStep() { return 1; }
export const api = {
  step: origStep,
  run() { return api.step(); },
};
function onlySafe() { return 2; }
export const safeApi = {
  target: onlySafe,
  runSafe() { return safeApi.target(); },
};
Reflect.ownKeys(safeApi);
export class Worker {
  work() { return onlySafe(); }
}
"#,
            ),
            (
                "node_modules/helperlib/cb.mjs",
                r#"export function invokeCallback(cb) {
  return cb();
}
"#,
            ),
            (
                "node_modules/secondlib/package.json",
                r#"{"name":"secondlib","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/secondlib/index.mjs",
                r#"function internalPong() { return 7; }
export function ping() { return internalPong(); }
"#,
            ),
        ],
    );

    let write_cfg = |enabled: bool| {
        write_tree(
            root,
            &[(
                ".polint.toml",
                &format!(
                    "[languages.ts]\npackage_graphs = {enabled}\nentries = [\"src/main.mjs\"]\nloader = \"node\"\n"
                ),
            )],
        );
    };

    let plan = AnalysisPlan::from_capability_names_for_test(&["call_graph"]);

    // 1. Independent whole-program oracle (package_graphs = false, no store).
    write_cfg(false);
    let whole_loaded = load_config(root).expect("load whole config");
    let whole_hash = crate::cache::keys::config_hash(&whole_loaded);
    let whole_out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &whole_loaded,
        cache: &Cache::new("", false),
        config_digest: &whole_hash,
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("whole run");
    let whole_answers = whole_program_answers_from_db(&whole_out.db);
    let whole_edges = ordered_sdk_call_graph_edges(&whole_out);
    assert!(!whole_edges.is_empty(), "whole graph must have call edges");

    // 2. Cold enabled run: builds each distinct package once and stores them.
    write_cfg(true);
    let opt_loaded = load_config(root).expect("load opt-in config");
    let opt_hash = crate::cache::keys::config_hash(&opt_loaded);
    let enabled_cache = Cache::new(cache_dir.path(), true);

    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let _ = crate::ts::semantic_graph_build::take_ts_direct_binding_collection_calls_for_test();
    let _ = crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test();
    store.reset_counts();

    let cold_out = crate::analysis_kernel::package_graphs::with_test_package_graph_store(
        std::sync::Arc::clone(&store)
            as std::sync::Arc<dyn crate::cache::package_graphs::PackageGraphStore>,
        || {
            AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &opt_loaded,
                cache: &enabled_cache,
                config_digest: &opt_hash,
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
        },
    )
    .expect("cold enabled run");
    let cold_stats =
        crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let cold_ts_extracts =
        crate::ts::semantic_graph_build::take_ts_direct_binding_collection_calls_for_test();
    let cold_bridge_fallbacks =
        crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test();
    let (cold_gets, cold_puts) = store.reset_counts();

    assert_eq!(
        cold_stats.distinct_keys, 3,
        "app + helperlib + secondlib: {cold_stats:?}"
    );
    assert_eq!(cold_stats.hits, 0);
    assert_eq!(cold_stats.misses, 3);
    assert_eq!(cold_stats.builds, 3);
    assert_eq!(cold_stats.exports, 3);
    assert_eq!(cold_stats.fallbacks, 0);
    assert_eq!(cold_bridge_fallbacks, 0);
    assert_eq!(cold_gets, 3);
    assert_eq!(cold_puts, 3);
    assert_eq!(
        cold_ts_extracts, 3,
        "only the 3 isolated package builds should extract TS direct bindings, not the outer run"
    );

    let cold_answers = whole_program_answers_from_db(&cold_out.db);
    let cold_edges = ordered_sdk_call_graph_edges(&cold_out);
    assert_answers_equal(&whole_answers, &cold_answers);
    assert_eq!(
        cold_edges, whole_edges,
        "cold ordered SDK CallGraph edges must match whole"
    );

    // 3. Warm enabled run: zero package builds, zero exports, zero TS semantic extraction!
    let warm_out = crate::analysis_kernel::package_graphs::with_test_package_graph_store(
        std::sync::Arc::clone(&store)
            as std::sync::Arc<dyn crate::cache::package_graphs::PackageGraphStore>,
        || {
            AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &opt_loaded,
                cache: &enabled_cache,
                config_digest: &opt_hash,
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
        },
    )
    .expect("warm enabled run");
    let warm_stats =
        crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let warm_ts_extracts =
        crate::ts::semantic_graph_build::take_ts_direct_binding_collection_calls_for_test();
    let warm_bridge_fallbacks =
        crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test();
    let (warm_gets, warm_puts) = store.reset_counts();

    assert_eq!(
        warm_stats.hits, 3,
        "all 3 graphs must hit on warm run: {warm_stats:?}"
    );
    assert_eq!(warm_stats.misses, 0);
    assert_eq!(warm_stats.builds, 0);
    assert_eq!(warm_stats.exports, 0);
    assert_eq!(warm_stats.fallbacks, 0);
    assert_eq!(warm_bridge_fallbacks, 0);
    assert_eq!(warm_gets, 3);
    assert_eq!(warm_puts, 0);
    assert_eq!(
        warm_ts_extracts, 0,
        "warm run must completely skip TS direct-binding/object-model/value-flow extraction"
    );

    let warm_answers = whole_program_answers_from_db(&warm_out.db);
    let warm_edges = ordered_sdk_call_graph_edges(&warm_out);
    assert_answers_equal(&whole_answers, &warm_answers);
    assert_eq!(
        warm_edges, whole_edges,
        "warm ordered SDK CallGraph edges must match whole"
    );

    // Verify cross-package write prevented stale stronger exact claim and exact-open stays open.
    let step_call = answer_reaching(&warm_answers, "origStep");
    assert!(
        step_call
            .targets
            .iter()
            .any(|t| t.ends_with("#patchedStep")),
        "outside write must add patchedStep candidate: {step_call:?}"
    );
    assert!(
        !matches!(
            step_call.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..)
        ),
        "outside write must downgrade exact claim to conservative: {step_call:?}"
    );
    let safe_call = answer_reaching(&warm_answers, "onlySafe");
    assert!(
        matches!(safe_call.claim, EdgeClaim::ExactOpen(..)),
        "escaped object with no outside write stays ExactOpen: {safe_call:?}"
    );

    // Exercise SDK forward, reverse, exact-only, conservative, and path queries
    // identically on BOTH the independent whole oracle and the warm stored run.
    let assert_sdk_queries = |label: &str, out: &crate::analysis_kernel::KernelOutput| {
        let funcs = Functions::build(&out.db);
        let cg = CallGraph::build(&out.db);
        let run_app = funcs.iter().find(|f| f.name == "runApp").expect("runApp");
        let app_callback = funcs
            .iter()
            .find(|f| f.name == "appCallback")
            .expect("appCallback");
        let ping = funcs.iter().find(|f| f.name == "ping").expect("ping");
        let internal_pong = funcs
            .iter()
            .find(|f| f.name == "internalPong")
            .expect("internalPong");
        let patched = funcs
            .iter()
            .find(|f| f.name == "patchedStep")
            .expect("patchedStep");

        let exact_only_walk = CallGraphWalk::new(8).with_min_precision(CallEdgePrecision::Exact);
        let exact_tier_walk =
            CallGraphWalk::new(8).with_min_precision(CallEdgePrecision::SetupAware);
        let conservative_walk =
            CallGraphWalk::new(8).with_min_precision(CallEdgePrecision::Conservative);

        // Separate exact chain: ping -> internalPong (strict Exact) and
        // appCallback -> ping -> internalPong (exact tier).
        assert!(
            cg.reachable(ping.id, exact_only_walk)
                .contains(internal_pong.id),
            "{label}: strict Exact walk must reach internalPong from ping"
        );
        assert!(
            cg.reachable(app_callback.id, exact_tier_walk)
                .contains(internal_pong.id),
            "{label}: exact-tier walk must reach secondlib::internalPong from appCallback"
        );
        assert!(
            !cg.paths(app_callback.id, internal_pong.id, exact_tier_walk, 4)
                .is_empty(),
            "{label}: exact-tier paths from appCallback to internalPong must be non-empty"
        );

        // Conservative callback path (runApp -> invokeCallback -> appCallback -> ping -> internalPong)
        // and outside-written field (patchedStep) must be ABSENT from exact-only/exact-tier
        // reachability from runApp, and PRESENT in conservative reachability.
        let exact_only_from_run = cg.reachable(run_app.id, exact_only_walk);
        let exact_tier_from_run = cg.reachable(run_app.id, exact_tier_walk);
        assert!(
            !exact_only_from_run.contains(internal_pong.id)
                && !exact_tier_from_run.contains(internal_pong.id),
            "{label}: conservative callback to internalPong must be absent from exact reachability from runApp"
        );
        assert!(
            !exact_only_from_run.contains(patched.id) && !exact_tier_from_run.contains(patched.id),
            "{label}: outside-written field patchedStep must be absent from exact reachability from runApp"
        );

        let conservative_reach = cg.reachable(run_app.id, conservative_walk);
        assert!(
            conservative_reach.contains(internal_pong.id),
            "{label}: conservative walk must reach secondlib::internalPong via exported callback through helperlib"
        );
        assert!(
            conservative_reach.contains(patched.id),
            "{label}: conservative walk must reach patchedStep"
        );
        assert!(
            cg.callers(internal_pong.id).next().is_some(),
            "{label}: reverse callers(internalPong) must be populated"
        );
    };
    assert_sdk_queries("whole", &whole_out);
    assert_sdk_queries("cold", &cold_out);
    assert_sdk_queries("warm", &warm_out);

    // 4. Corrupt one stored object -> must detect, rebuild, repair, and match whole.
    let put_keys = store.recorded_put_keys();
    let victim = put_keys[0];
    let victim_file = store_dir.join(format!("{}.plpg", victim.to_hex()));
    let mut bytes = std::fs::read(&victim_file).expect("read stored plpg");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&victim_file, bytes).expect("corrupt stored plpg");

    let repair_out = crate::analysis_kernel::package_graphs::with_test_package_graph_store(
        std::sync::Arc::clone(&store)
            as std::sync::Arc<dyn crate::cache::package_graphs::PackageGraphStore>,
        || {
            AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &opt_loaded,
                cache: &enabled_cache,
                config_digest: &opt_hash,
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
        },
    )
    .expect("repair run");
    let repair_stats =
        crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let _ = crate::ts::semantic_graph_build::take_ts_direct_binding_collection_calls_for_test();
    store.reset_counts();
    assert_eq!(repair_stats.hits, 2);
    assert_eq!(repair_stats.repairs, 1);
    assert_eq!(repair_stats.builds, 1);
    assert_eq!(repair_stats.store_puts, 1);
    assert_eq!(
        ordered_sdk_call_graph_edges(&repair_out),
        whole_edges,
        "repaired run must match whole"
    );

    // 5. Third run hits the repaired object with zero builds!
    let post_repair_out = crate::analysis_kernel::package_graphs::with_test_package_graph_store(
        std::sync::Arc::clone(&store)
            as std::sync::Arc<dyn crate::cache::package_graphs::PackageGraphStore>,
        || {
            AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &opt_loaded,
                cache: &enabled_cache,
                config_digest: &opt_hash,
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
        },
    )
    .expect("post-repair warm run");
    let post_stats =
        crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let post_ts_extracts =
        crate::ts::semantic_graph_build::take_ts_direct_binding_collection_calls_for_test();
    store.reset_counts();
    assert_eq!(post_stats.hits, 3);
    assert_eq!(post_stats.builds, 0);
    assert_eq!(post_stats.repairs, 0);
    assert_eq!(post_ts_extracts, 0);
    assert_eq!(ordered_sdk_call_graph_edges(&post_repair_out), whole_edges);

    // 6. Disabled analysis cache still gives identical opted-in answers with ZERO store I/O.
    let disabled_out = crate::analysis_kernel::package_graphs::with_test_package_graph_store(
        std::sync::Arc::clone(&store)
            as std::sync::Arc<dyn crate::cache::package_graphs::PackageGraphStore>,
        || {
            AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &opt_loaded,
                cache: &Cache::new("", false),
                config_digest: &opt_hash,
                rule_digest: "rules",
                plan: &plan,
                parallel: false,
            })
        },
    )
    .expect("disabled cache run");
    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let _ = crate::ts::semantic_graph_build::take_ts_direct_binding_collection_calls_for_test();
    let (disabled_gets, disabled_puts) = store.reset_counts();
    assert_eq!(
        disabled_gets, 0,
        "disabled cache must perform zero store reads"
    );
    assert_eq!(
        disabled_puts, 0,
        "disabled cache must perform zero store writes"
    );
    assert_eq!(ordered_sdk_call_graph_edges(&disabled_out), whole_edges);
}

#[test]
fn stored_package_graphs_invalidation_matrix() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let store_dir = cache_dir.path().join("package-graphs").join("v1");
    let store = CountingPackageGraphStore::new(&store_dir);
    let enabled_cache = Cache::new(cache_dir.path(), true);
    let plan = AnalysisPlan::from_capability_names_for_test(&["call_graph"]);

    write_tree(
        root,
        &[
            (
                "package.json",
                r#"{"name":"matrix-app","version":"1.0.0","type":"module"}"#,
            ),
            (
                ".polint.toml",
                "[languages.ts]\npackage_graphs = true\nentries = [\"src/main.mjs\"]\nloader = \"node\"\n",
            ),
            (
                "src/main.mjs",
                "import { alpha } from 'pkg-a';\nimport { beta } from 'pkg-b';\nexport function start() { return alpha() + beta(); }\n",
            ),
            (
                "node_modules/pkg-a/package.json",
                r#"{"name":"pkg-a","version":"1.0.0","type":"module","exports":{"node":"./node.mjs","default":"./def.mjs"}}"#,
            ),
            (
                "node_modules/pkg-a/node.mjs",
                "import data from './data.json';\nfunction aOne() { return data.v; }\nexport function alpha() { return aOne(); }\n",
            ),
            (
                "node_modules/pkg-a/def.mjs",
                "function aTwo() { return 2; }\nexport function alpha() { return aTwo(); }\n",
            ),
            ("node_modules/pkg-a/data.json", r#"{"v":1}"#),
            // pkg-b imports a nested copy of identical pkg-leaf, and pkg-a does too -> duplicate install sharing!
            (
                "node_modules/pkg-b/package.json",
                r#"{"name":"pkg-b","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/pkg-b/index.mjs",
                "import { leaf } from 'pkg-leaf';\nexport function beta() { return leaf(); }\n",
            ),
            (
                "node_modules/pkg-b/node_modules/pkg-leaf/package.json",
                r#"{"name":"pkg-leaf","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/pkg-b/node_modules/pkg-leaf/index.mjs",
                "function leafImpl() { return 10; }\nexport function leaf() { return leafImpl(); }\n",
            ),
            (
                "node_modules/pkg-leaf/package.json",
                r#"{"name":"pkg-leaf","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/pkg-leaf/index.mjs",
                "function leafImpl() { return 10; }\nexport function leaf() { return leafImpl(); }\n",
            ),
        ],
    );
    // Also import top-level pkg-leaf from app so both identical pkg-leaf installs are selected.
    write_tree(
        root,
        &[(
            "src/main.mjs",
            "import { alpha } from 'pkg-a';\nimport { beta } from 'pkg-b';\nimport { leaf } from 'pkg-leaf';\nexport function start() { return alpha() + beta() + leaf(); }\n",
        )],
    );

    let run = || {
        let loaded = load_config(root).expect("load config");
        let hash = crate::cache::keys::config_hash(&loaded);
        let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
        let out = crate::analysis_kernel::package_graphs::with_test_package_graph_store(
            std::sync::Arc::clone(&store)
                as std::sync::Arc<dyn crate::cache::package_graphs::PackageGraphStore>,
            || {
                AnalysisKernel::run_for_rule_check(KernelInput {
                    loaded: &loaded,
                    cache: &enabled_cache,
                    config_digest: &hash,
                    rule_digest: "rules",
                    plan: &plan,
                    parallel: false,
                })
            },
        )
        .expect("run");
        let stats = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
        (out, stats)
    };

    // 1. Cold run: 5 packages (app, pkg-a, pkg-b, pkg-leaf, pkg-b/node_modules/pkg-leaf),
    //    only 4 distinct GraphKeys because the two identical pkg-leaf installs share 1 graph!
    let (cold_out, s1) = run();
    assert_eq!(
        s1.distinct_keys, 4,
        "duplicate identical installs must deduplicate: {s1:?}"
    );
    assert_eq!(s1.reused_duplicate_keys, 1);
    assert_eq!(s1.builds, 4);
    assert_eq!(s1.hits, 0);
    // Yet runtime Functions retains separate FunctionIds and paths for both installs!
    let leaf_paths: BTreeSet<String> = cold_out
        .db
        .functions()
        .iter()
        .filter(|f| f.name == "leafImpl")
        .map(|f| cold_out.db.path_for(f.file))
        .collect();
    assert_eq!(
        leaf_paths,
        BTreeSet::from([
            "node_modules/pkg-b/node_modules/pkg-leaf/index.mjs".to_string(),
            "node_modules/pkg-leaf/index.mjs".to_string(),
        ])
    );

    // 2. App-only edit: only app rebuilds (1 build), all 3 distinct deps stay hot!
    write_tree(
        root,
        &[(
            "src/main.mjs",
            "import { alpha } from 'pkg-a';\nimport { beta } from 'pkg-b';\nimport { leaf } from 'pkg-leaf';\nexport function start() { return alpha() + beta() + leaf() + 1; }\n",
        )],
    );
    let (_, s2) = run();
    assert_eq!(s2.builds, 1, "app-only edit must rebuild only app: {s2:?}");
    assert_eq!(s2.hits, 3, "all 3 distinct deps must stay hot: {s2:?}");

    // 3. Same-name/version/size/mtime edit in pkg-a: invalidates ONLY pkg-a!
    let pkg_a_node = root.join("node_modules/pkg-a/node.mjs");
    let orig_meta = std::fs::metadata(&pkg_a_node).expect("meta");
    let orig_mtime = orig_meta.modified().expect("mtime");
    let orig_body = std::fs::read_to_string(&pkg_a_node).expect("read");
    let edited_body = orig_body.replace("aOne", "aTwo");
    assert_eq!(orig_body.len(), edited_body.len(), "exact same byte length");
    std::fs::write(&pkg_a_node, edited_body).expect("write");
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&pkg_a_node)
        .expect("open");
    f.set_modified(orig_mtime).expect("preserve mtime");
    drop(f);

    let (_, s3) = run();
    assert_eq!(
        s3.builds, 1,
        "same-size/mtime edit in pkg-a must invalidate only pkg-a: {s3:?}"
    );
    assert_eq!(s3.hits, 3, "app and other deps must stay hot: {s3:?}");

    // 4. Data file change inside pkg-a invalidates ONLY pkg-a!
    write_tree(root, &[("node_modules/pkg-a/data.json", r#"{"v":2}"#)]);
    let (_, s4) = run();
    assert_eq!(
        s4.builds, 1,
        "data.json change invalidates only pkg-a: {s4:?}"
    );
    assert_eq!(s4.hits, 3);

    // 5. Condition / loader change invalidates cached graphs.
    write_tree(
        root,
        &[(
            ".polint.toml",
            "[languages.ts]\npackage_graphs = true\nentries = [\"src/main.mjs\"]\nloader = \"without_node\"\n",
        )],
    );
    let (_, s5) = run();
    assert_eq!(s5.hits, 0, "loader change must miss: {s5:?}");
    assert_eq!(s5.builds, 4);

    // 6. Condition order change invalidates (distinct fresh profiles)!
    write_tree(
        root,
        &[(
            ".polint.toml",
            "[languages.ts]\npackage_graphs = true\nentries = [\"src/main.mjs\"]\nconditions = [\"worker\", \"default\"]\n",
        )],
    );
    let (_, s6a) = run();
    assert_eq!(s6a.hits, 0, "new conditions profile must miss: {s6a:?}");
    assert_eq!(s6a.builds, 4);
    write_tree(
        root,
        &[(
            ".polint.toml",
            "[languages.ts]\npackage_graphs = true\nentries = [\"src/main.mjs\"]\nconditions = [\"default\", \"worker\"]\n",
        )],
    );
    let (_, s6b) = run();
    assert_eq!(s6b.hits, 0, "reordered conditions must invalidate: {s6b:?}");
    assert_eq!(s6b.builds, 4);
    // And matching canonical loader="node" via explicit conditions=["node", "default"] hits!
    write_tree(
        root,
        &[(
            ".polint.toml",
            "[languages.ts]\npackage_graphs = true\nentries = [\"src/main.mjs\"]\nconditions = [\"node\", \"default\"]\n",
        )],
    );
    let (_, s6c) = run();
    assert_eq!(
        s6c.hits, 4,
        "canonical equivalent conditions must hit: {s6c:?}"
    );
    assert_eq!(s6c.builds, 0);

    // 7. Nested manifest / exports order change in pkg-a invalidates only pkg-a!
    write_tree(
        root,
        &[(
            "node_modules/pkg-a/package.json",
            r#"{"name":"pkg-a","version":"1.0.0","type":"module","exports":{"default":"./def.mjs","node":"./node.mjs"}}"#,
        )],
    );
    let (_, s7) = run();
    assert_eq!(
        s7.builds, 1,
        "exports order change in pkg-a rebuilds only pkg-a: {s7:?}"
    );
    assert_eq!(s7.hits, 3);

    // 8. Redirecting import to a different version/install relinks with hot unchanged graphs!
    write_tree(
        root,
        &[
            (
                "node_modules/pkg-b/node_modules/pkg-leaf/package.json",
                r#"{"name":"pkg-leaf","version":"2.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/pkg-b/node_modules/pkg-leaf/index.mjs",
                "function leafV2() { return 20; }\nexport function leaf() { return leafV2(); }\n",
            ),
        ],
    );
    let (v2_out, s8) = run();
    // pkg-b's caller graph stays HOT because external target version is NOT in pkg-b's key!
    assert_eq!(
        s8.distinct_keys, 5,
        "two versions of pkg-leaf now have distinct keys: {s8:?}"
    );
    assert_eq!(
        s8.builds, 1,
        "only new pkg-leaf@2.0.0 builds; pkg-b and app stay hot: {s8:?}"
    );
    assert_eq!(s8.hits, 4);
    let v2_edges = ordered_sdk_call_graph_edges(&v2_out);
    assert!(
        v2_edges.iter().any(|e| e.4.contains("#leafV2")),
        "relinked graph must reach leafV2: {v2_edges:?}"
    );
    assert!(
        v2_edges.iter().any(|e| e.4.contains("#leafImpl")),
        "top-level pkg-leaf@1.0.0 must still reach leafImpl"
    );

    // 9. Swapping valid .plpg files between two known active keys must trigger
    // exactly two repairs on the next run, followed by all hits and zero repairs.
    for entry in std::fs::read_dir(&store_dir).expect("read_dir before clear") {
        let path = entry.expect("dir entry").path();
        if path.extension().is_some_and(|e| e == "plpg") {
            std::fs::remove_file(&path).expect("remove historical .plpg");
        }
    }
    let (_, s_seed) = run();
    assert_eq!(s_seed.distinct_keys, 5);
    assert_eq!(s_seed.builds, 5);
    let mut active_files: Vec<_> = std::fs::read_dir(&store_dir)
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "plpg"))
        .collect();
    active_files.sort();
    assert_eq!(
        active_files.len(),
        5,
        "expected exactly the 5 active .plpg objects: {active_files:?}"
    );
    let a = std::fs::read(&active_files[0]).expect("read active[0]");
    let b = std::fs::read(&active_files[1]).expect("read active[1]");
    assert_ne!(
        a, b,
        "two distinct active keys must hold distinct graph objects"
    );
    std::fs::write(&active_files[0], &b).expect("swap b into active[0]");
    std::fs::write(&active_files[1], &a).expect("swap a into active[1]");

    let (repaired_out, s_swap) = run();
    assert_eq!(ordered_sdk_call_graph_edges(&repaired_out), v2_edges);
    assert_eq!(
        s_swap.repairs, 2,
        "swapping two active objects must trigger exactly 2 repairs: {s_swap:?}"
    );
    assert_eq!(
        s_swap.builds, 2,
        "only the 2 swapped packages should rebuild: {s_swap:?}"
    );
    assert_eq!(
        s_swap.hits, 3,
        "the other 3 active packages must stay hot: {s_swap:?}"
    );

    let (post_repair_out, s_post) = run();
    assert_eq!(ordered_sdk_call_graph_edges(&post_repair_out), v2_edges);
    assert_eq!(
        s_post.repairs, 0,
        "post-repair run must need 0 repairs: {s_post:?}"
    );
    assert_eq!(
        s_post.builds, 0,
        "post-repair run must build 0 graphs: {s_post:?}"
    );
    assert_eq!(
        s_post.hits, 5,
        "post-repair run must hit all 5 active graphs: {s_post:?}"
    );
}

#[test]
fn stored_package_graphs_implicit_roots_mixed_go_optional_demand_and_fallbacks() {
    use crate::sdk::__private::FactView;
    use crate::sdk::prelude::{CallGraph, Functions};

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let store_dir = cache_dir.path().join("package-graphs").join("v1");
    let enabled_cache = Cache::new(cache_dir.path(), true);

    write_tree(
        root,
        &[
            (
                "package.json",
                r#"{"name":"mixed-app","version":"1.0.0","type":"module"}"#,
            ),
            (
                ".polint.toml",
                "[languages.ts]\npackage_graphs = true\nloader = \"node\"\n",
            ),
            (
                "src/app.mjs",
                "import { greet } from 'greeter';\nexport function runTs() { return greet(); }\n",
            ),
            (
                "node_modules/greeter/package.json",
                r#"{"name":"greeter","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/greeter/index.mjs",
                "function sayHi() { return 'hi'; }\nexport function greet() { return sayHi(); }\n",
            ),
            (
                "node_modules/unused-dep/package.json",
                r#"{"name":"unused-dep","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/unused-dep/index.mjs",
                "export function neverLoaded() { return 0; }\n",
            ),
            #[cfg(feature = "lang-go")]
            (
                "cmd/main.go",
                "package main\nfunc helperGo() {}\nfunc main() { helperGo() }\n",
            ),
        ],
    );

    let loaded = load_config(root).expect("load config");
    let hash = crate::cache::keys::config_hash(&loaded);

    // 1. Syntax-only demand never creates the package-graph store directory.
    let syntax_plan = AnalysisPlan::from_capability_names_for_test(&["functions"]);
    let _ = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &enabled_cache,
        config_digest: &hash,
        rule_digest: "syntax-only",
        plan: &syntax_plan,
        parallel: false,
    })
    .expect("syntax run");
    assert!(
        !store_dir.exists(),
        "syntax-only check must not create package-graphs store dir"
    );

    // 2. Implicit roots with CallGraph demand: loads Go + app TS + reachable greeter, NOT unused-dep!
    let cg_plan = AnalysisPlan::from_capability_names_for_test(&["call_graph"]);
    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &enabled_cache,
        config_digest: &hash,
        rule_digest: "cg",
        plan: &cg_plan,
        parallel: false,
    })
    .expect("mixed implicit-root run");
    let stats = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    assert_eq!(stats.builds, 2, "app + greeter only: {stats:?}");
    assert!(store_dir.exists(), "CallGraph run must populate store dir");

    let paths: BTreeSet<String> = out
        .db
        .files()
        .iter()
        .map(|f| f.relative_path.clone())
        .collect();
    #[cfg(feature = "lang-go")]
    assert!(
        paths.contains("cmd/main.go"),
        "Go file preserved: {paths:?}"
    );
    assert!(paths.contains("src/app.mjs"), "app TS loaded: {paths:?}");
    assert!(
        paths.contains("node_modules/greeter/index.mjs"),
        "reachable dep loaded: {paths:?}"
    );
    assert!(
        !paths.contains("node_modules/unused-dep/index.mjs"),
        "unreachable dep must NOT be walked: {paths:?}"
    );

    let funcs = Functions::build(&out.db);
    let cg = CallGraph::build(&out.db);
    let run_ts = funcs.iter().find(|f| f.name == "runTs").expect("runTs");
    let say_hi = funcs.iter().find(|f| f.name == "sayHi").expect("sayHi");
    assert!(
        cg.reachable(run_ts.id, crate::sdk::prelude::CallGraphWalk::new(4))
            .contains(say_hi.id),
        "runTs must reach greeter::sayHi"
    );

    // 3. Optional CallGraph demand also triggers warm package-graph reuse!
    let opt_meta = crate::core::RuleMeta {
        id: "test/optional-call-graph".to_string(),
        description: "optional call graph demand".to_string(),
        severity: crate::diagnostics::Severity::Warn,
        kind: crate::core::RuleKind::Check,
    };
    let opt_rule = crate::core::Rule::from_parts_with_fact_views(
        move || opt_meta.clone(),
        || crate::core::Capabilities::new().call_graph_optional(),
        vec![crate::rule_manifest::FactViewRequirement::generated(
            "CallGraph",
            "polint::sdk::facts::CallGraph<'_>",
            "call_graph",
            "graph",
        )],
        |_db, _ctx| Ok(()),
    );
    let opt_plan = AnalysisPlan::from_rules(&[opt_rule], None, &BTreeMap::new());
    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let _ = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &enabled_cache,
        config_digest: &hash,
        rule_digest: "opt-cg",
        plan: &opt_plan,
        parallel: false,
    })
    .expect("optional demand run");
    let opt_stats = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    assert_eq!(
        opt_stats.hits, 2,
        "optional CallGraph demand must hit warm graphs: {opt_stats:?}"
    );
    assert_eq!(opt_stats.builds, 0);

    // 4. Real valid root adaptation model applies on a warm stored run without
    // rebuilding package graphs and matches whole-program analysis; removing the
    // model updates the warm result immediately.
    let interner = out.db.stable_key_interner();
    let callsite_node_key = out
        .db
        .semantic_nodes()
        .iter()
        .find(|node| {
            matches!(
                node.kind,
                crate::analysis_neutral::semantic_graph::facts::NodeKind::Callsite(_)
            )
        })
        .map(|node| interner.resolve(node.stable_key).to_string())
        .expect("real callsite semantic node");
    let target_fn_key = out
        .db
        .semantic_nodes()
        .iter()
        .find(|node| {
            matches!(
                node.kind,
                crate::analysis_neutral::semantic_graph::facts::NodeKind::Function(_)
            )
        })
        .map(|node| interner.resolve(node.stable_key).to_string())
        .expect("real function semantic node");
    write_tree(
        root,
        &[(
            ".polint/models/real_edge.toml",
            &format!(
                r#"
[[facts]]
source_pattern = "{callsite_node_key}"
target_pattern = "{target_fn_key}"
confidence = "conservative"
language = "javascript"
scope = "src/app.mjs"
evidence = ["src/app.mjs:1"]
"#
            ),
        )],
    );
    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let _ = crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test();
    let model_warm = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &enabled_cache,
        config_digest: &hash,
        rule_digest: "cg-real-model-warm",
        plan: &cg_plan,
        parallel: false,
    })
    .expect("real model warm run succeeds");
    let model_stats =
        crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let model_fb =
        crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test();
    assert_eq!(
        model_fb, 0,
        "valid root model must apply on bridged graph without fallback"
    );
    assert_eq!(
        model_stats.hits, 2,
        "valid root model must keep package graphs warm: {model_stats:?}"
    );
    assert_eq!(
        model_stats.builds, 0,
        "valid root model must not rebuild package graphs: {model_stats:?}"
    );
    assert_eq!(
        model_warm.db.adaptation_model_facts().len(),
        1,
        "valid root model must be accepted"
    );
    // Compare against whole-program analysis with the same real root model.
    let mut whole_model_loaded = loaded.clone();
    whole_model_loaded
        .config
        .languages
        .ts
        .insert("package_graphs".to_string(), toml::Value::Boolean(false));
    whole_model_loaded.config.languages.ts.insert(
        "entries".to_string(),
        toml::Value::Array(vec![toml::Value::String("src/app.mjs".to_string())]),
    );
    let whole_model_hash = crate::cache::keys::config_hash(&whole_model_loaded);
    let disabled_cache = crate::cache::Cache::new(cache_dir.path().join("disabled-model"), false);
    let model_whole = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &whole_model_loaded,
        cache: &disabled_cache,
        config_digest: &whole_model_hash,
        rule_digest: "cg-real-model-whole",
        plan: &cg_plan,
        parallel: false,
    })
    .expect("real model whole run succeeds");
    assert_eq!(
        model_whole.db.adaptation_model_facts().len(),
        1,
        "whole run must accept the same root model"
    );
    assert_eq!(
        ordered_sdk_call_graph_edges(&model_warm),
        ordered_sdk_call_graph_edges(&model_whole),
        "warm stored run with real root model must equal whole-program edges"
    );
    std::fs::remove_file(root.join(".polint/models/real_edge.toml")).expect("remove real model");
    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let after_remove = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &enabled_cache,
        config_digest: &hash,
        rule_digest: "cg-real-model-removed",
        plan: &cg_plan,
        parallel: false,
    })
    .expect("post-removal warm run succeeds");
    let after_stats =
        crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    assert_eq!(after_stats.hits, 2);
    assert_eq!(after_stats.builds, 0);
    assert_eq!(after_remove.db.adaptation_model_facts().len(), 0);
    assert_eq!(
        ordered_sdk_call_graph_edges(&after_remove),
        ordered_sdk_call_graph_edges(&out),
        "removing root model must immediately restore original warm edges"
    );

    // 5. Root adaptation model referencing a non-bridged identity cleanly falls back to whole.
    write_tree(
        root,
        &[(
            ".polint/models/unrepresented.toml",
            r#"
[[facts]]
source_pattern = "5:scope|8:identity=29:nonexistent-whole-only-marker|9:node_kind=10:value_flow"
target_pattern = "5:scope|8:identity=30:nonexistent-whole-only-marker2|9:node_kind=10:value_flow"
confidence = "conservative"
language = "javascript"
scope = "test"
evidence = ["fallback_test"]
"#,
        )],
    );
    let _ = crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test();
    let fb_out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &enabled_cache,
        config_digest: &hash,
        rule_digest: "cg-model-fb",
        plan: &cg_plan,
        parallel: false,
    })
    .expect("fallback run succeeds");
    let fb_count =
        crate::analysis_kernel::package_graphs::take_prepared_ts_bridge_fallbacks_for_test();
    assert_eq!(
        fb_count, 1,
        "unrepresented root model pattern must trigger clean fallback to whole-program build"
    );
    assert_eq!(
        ordered_sdk_call_graph_edges(&fb_out),
        ordered_sdk_call_graph_edges(&out),
        "fallback run must still deliver complete call-graph edges"
    );
}

#[test]
fn selection_double_excluded_package_entries_and_gated_fingerprints() {
    use crate::ts::module_graph::selection::{
        SelectionOpenReason, SelectionOptions, SelectionRoot, select_from_entries_with_options,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_tree(
        root,
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","type":"module","exports":"./dist/index.mjs"}"#,
            ),
            (
                "src/main.mjs",
                "import data from './big.json';\nimport './b.mjs';\nexport const x = data.v;\n",
            ),
            (
                "src/b.mjs",
                "import data from './big.json';\nexport const y = data.v;\n",
            ),
            (
                "dist/index.mjs",
                "export function ignoredEntry() { return 1; }\n",
            ),
        ],
    );
    // Write a >16 MiB JSON data file to prove inactive fingerprinting neither reads
    // nor emits TooLarge on JSON data targets.
    let big_json = format!(
        r#"{{"v":"{}"}}"#,
        "a".repeat(crate::fs::SOURCE_FILE_MAX_BYTES as usize + 32)
    );
    std::fs::write(root.join("src/big.json"), big_json).expect("write big.json");

    let mut exclude_builder = globset::GlobSetBuilder::new();
    exclude_builder.add(globset::Glob::new("dist/**").expect("glob"));
    let excludes = exclude_builder.build().expect("globset");

    // 1. Two excluded package entries pointing to the same excluded file must NOT error.
    let seeds = vec![
        SelectionRoot::File("src/main.mjs".to_string()),
        SelectionRoot::PackageEntry {
            subpath: None,
            syntax: ImportSyntax::Import,
        },
        SelectionRoot::PackageEntry {
            subpath: None,
            syntax: ImportSyntax::Require,
        },
    ];
    let inactive_opts = SelectionOptions {
        workspace_excludes: Some(&excludes),
        packages: None,
        implicit_app_include: None,
        implicit_app_scope: None,
        implicit_app_allowed_files: None,
        omit_loose_node_modules: false,
        collect_fingerprints: false,
    };
    let out_inactive = select_from_entries_with_options(
        root,
        &seeds,
        &TsResolverConfig::Configured(TsLoaderProfile::node()),
        &inactive_opts,
    )
    .expect("two excluded package entries must succeed without aborting");
    assert_eq!(
        out_inactive.excluded_files,
        vec!["dist/index.mjs".to_string()]
    );
    assert!(
        out_inactive.source_sha256.is_empty(),
        "inactive selection must not hash sources"
    );
    assert!(
        out_inactive.data_sha256.is_empty(),
        "inactive selection must not hash JSON data files"
    );
    assert!(
        out_inactive
            .whole_data_files
            .contains(&"src/big.json".to_string()),
        "inactive selection must still record JSON path without reading/rejecting oversized JSON"
    );
    assert!(
        !out_inactive
            .issues
            .iter()
            .any(|i| i.reason == SelectionOpenReason::TooLarge),
        "inactive selection must not emit TooLarge for JSON data files: {:?}",
        out_inactive.issues
    );

    // 2. Active fingerprinting hashes sources and reads a normal JSON data file once.
    std::fs::write(root.join("src/big.json"), r#"{"v":"ok"}"#).expect("write small json");
    let active_opts = SelectionOptions {
        workspace_excludes: Some(&excludes),
        packages: None,
        implicit_app_include: None,
        implicit_app_scope: None,
        implicit_app_allowed_files: None,
        omit_loose_node_modules: true,
        collect_fingerprints: true,
    };
    let out_active = select_from_entries_with_options(
        root,
        &seeds,
        &TsResolverConfig::Configured(TsLoaderProfile::node()),
        &active_opts,
    )
    .expect("active selection succeeds");
    assert_eq!(out_active.source_sha256.len(), 2);
    assert_eq!(out_active.data_sha256.len(), 1);
    assert!(out_active.data_sha256.contains_key("src/big.json"));
}

#[test]
fn selection_retains_unreadable_source_for_loader_and_refuses_stored_reuse() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let cache_dir = tempfile::tempdir().expect("cache dir");
    write_tree(
        root,
        &[
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","type":"module"}"#,
            ),
            (
                ".polint.toml",
                r#"
[languages.ts]
package_graphs = true
entries = ["main.mjs"]
loader = "node"
"#,
            ),
            (
                "main.mjs",
                "import './bad.mjs';\nexport function run() { return 1; }\n",
            ),
        ],
    );
    // 1. Oversize file (>16 MiB) must stay in whole_source_files so fs emits polint/capability,
    // and package-graph reuse must refuse to cache/project it.
    let big = " ".repeat(crate::fs::SOURCE_FILE_MAX_BYTES as usize + 1);
    std::fs::write(root.join("bad.mjs"), big).expect("write oversize");

    let loaded = crate::config::load_config(root).expect("load config");
    let hash = crate::cache::keys::config_hash(&loaded);
    let cache = crate::cache::Cache::new(cache_dir.path().join("analysis"), true);
    let plan = AnalysisPlan::from_capability_names(&["call_graph"]);
    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: &hash,
        rule_digest: "oversize-check",
        plan: &plan,
        parallel: false,
    })
    .expect("oversize check returns diagnostics");
    let stats = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    assert_eq!(
        stats.store_puts, 0,
        "oversize run must not publish any graph: {stats:?}"
    );
    assert_eq!(
        stats.fallbacks, 1,
        "oversize run must fall back from stored reuse: {stats:?}"
    );
    assert!(
        out.diagnostics.iter().any(|d| {
            d.rule_id == "polint/capability" && d.severity == crate::diagnostics::Severity::Error
        }),
        "oversize selected source must still emit polint/capability error: {:?}",
        out.diagnostics
    );

    // 2. Invalid UTF-8 selected source must return an error from kernel loading.
    std::fs::write(root.join("bad.mjs"), [0xff_u8]).expect("write invalid utf8");
    let err = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: &hash,
        rule_digest: "invalid-utf8-check",
        plan: &plan,
        parallel: false,
    });
    assert!(
        err.is_err(),
        "invalid UTF-8 selected source must fail kernel loading"
    );
}

#[test]
fn implicit_roots_respect_gitignore_and_do_not_reintroduce_ignored_app_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let cache_dir = tempfile::tempdir().expect("cache dir");
    // Initialize a git repo so .gitignore is honored by workspace discovery.
    std::fs::create_dir_all(root.join(".git")).expect("create .git");
    write_tree(
        root,
        &[
            (".gitignore", "generated.mjs\nnode_modules/\n"),
            (
                "package.json",
                r#"{"name":"app","version":"1.0.0","type":"module"}"#,
            ),
            (
                ".polint.toml",
                r#"
[languages.ts]
package_graphs = true
loader = "node"
"#,
            ),
            (
                "main.mjs",
                "import { callDep } from './generated.mjs';\nexport function run() { return callDep(); }\n",
            ),
            (
                "generated.mjs",
                "import { depFn } from 'deplib';\nexport function callDep() { return depFn(); }\n",
            ),
            (
                "node_modules/deplib/package.json",
                r#"{"name":"deplib","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
            ),
            (
                "node_modules/deplib/index.mjs",
                "export function depFn() { return 42; }\n",
            ),
        ],
    );

    let loaded = crate::config::load_config(root).expect("load config");
    let hash = crate::cache::keys::config_hash(&loaded);
    let cache = crate::cache::Cache::new(cache_dir.path().join("analysis"), true);
    let plan = AnalysisPlan::from_capability_names(&["call_graph"]);
    let _ = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: &hash,
        rule_digest: "implicit-gitignore",
        plan: &plan,
        parallel: false,
    })
    .expect("implicit root run succeeds");
    let stats = crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test();
    let loaded_paths: BTreeSet<&str> = out
        .db
        .files()
        .iter()
        .map(|f| f.relative_path.as_str())
        .collect();
    assert!(
        loaded_paths.contains("main.mjs"),
        "main.mjs must be loaded: {loaded_paths:?}"
    );
    assert!(
        !loaded_paths.contains("generated.mjs"),
        "git-ignored generated.mjs must NOT be reintroduced under implicit roots: {loaded_paths:?}"
    );
    assert!(
        !loaded_paths.contains("node_modules/deplib/index.mjs"),
        "dependency reachable only through git-ignored file must NOT be loaded: {loaded_paths:?}"
    );
    assert_eq!(
        stats.builds, 1,
        "only the root app graph should be built, not ignored dep: {stats:?}"
    );
}

#[test]
fn default_sdk_call_graph_path_order_is_preserved_without_package_graphs() {
    use crate::sdk::__private::FactView as _;
    use crate::sdk::prelude::*;

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let cache_dir = tempfile::tempdir().expect("cache dir");
    write_tree(
        root,
        &[(
            "main.mjs",
            r#"function sink() { return 1; }
function longFunctionName() { return sink(); }
function f() { return sink(); }
export function start() {
    longFunctionName();
    return f();
}
"#,
        )],
    );
    let loaded = crate::config::load_config(root).expect("load config");
    let hash = crate::cache::keys::config_hash(&loaded);
    let cache = crate::cache::Cache::new(cache_dir.path().join("analysis"), false);
    let plan = AnalysisPlan::from_capability_names(&["call_graph"]);
    let out = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: &hash,
        rule_digest: "default-sdk-order",
        plan: &plan,
        parallel: false,
    })
    .expect("default check succeeds");
    let functions = Functions::build(&out.db);
    let graph = CallGraph::build(&out.db);
    let start = functions
        .iter()
        .find(|func| func.name == "start")
        .expect("start")
        .id;
    let sink = functions
        .iter()
        .find(|func| func.name == "sink")
        .expect("sink")
        .id;
    let found = graph.paths(start, sink, CallGraphWalk::new(4), 1);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].len(), 2);
    let CallGraphCallee::Function(mid) = found[0][0].callee else {
        panic!("expected function callee");
    };
    let mid_name = functions
        .iter()
        .find(|func| func.id == mid)
        .expect("mid function")
        .name
        .as_str();
    assert_eq!(
        mid_name, "f",
        "default CallGraph path order must remain via `f`, matching base"
    );
}

/// A package is described on its own, and values cross into it only in the
/// graph solve. Otherwise every package that hands objects to a shared one
/// would be described together with all the others that do.
#[test]
fn packages_that_share_a_dependency_add_constraints_linearly() {
    let field_loads = |packages: usize| {
        let temp = tempfile::tempdir().expect("tempdir");
        let write = |path: &str, text: &str| {
            let path = temp.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
            std::fs::write(path, text).expect("write file");
        };
        let manifest = |name: &str| {
            format!(
                r#"{{"name":"{name}","version":"1.0.0","type":"module","exports":"./index.mjs"}}"#
            )
        };
        write("package.json", r#"{"name":"app","type":"module"}"#);
        write(
            "main.mjs",
            &(0..packages)
                .map(|n| format!("import {{ C{n} }} from \"c{n}\";\nC{n}.emit(C{n});\n"))
                .collect::<String>(),
        );
        write("node_modules/kit/package.json", &manifest("kit"));
        write(
            "node_modules/kit/index.mjs",
            "\
export class Emitter {
  constructor() { this.handlers = []; }
  on(name, fn) { this[name] = fn; this.handlers.push(fn); return this; }
  emit(event) { return this.handlers.map((fn) => fn(event, this)); }
}
export function extend(base, extra) { return Object.assign(Object.create(base), extra); }
export function wrap(value) {
  return { value, get inner() { return value; }, with(next) { return extend(value, next); } };
}
",
        );
        for n in 0..packages {
            let (import, child) = match n.checked_sub(1) {
                Some(last) => (
                    format!("import {{ C{last} }} from \"c{last}\";\n"),
                    format!("C{last}"),
                ),
                None => (String::new(), "{}".to_string()),
            };
            write(
                &format!("node_modules/c{n}/package.json"),
                &manifest(&format!("c{n}")),
            );
            write(
                &format!("node_modules/c{n}/index.mjs"),
                &format!(
                    "{import}import {{ Emitter, extend, wrap }} from \"kit\";
class E extends Emitter {{ start(o) {{ return this.on(\"x{n}\", () => o.start(this)); }} }}
export const C{n} = extend(new E(), {{
  own() {{ return wrap({child}).with({{ call() {{ return this.start({child}); }} }}); }},
}});
C{n}.start(wrap({child}).inner);
C{n}.own().call();
"
                ),
            );
        }
        run(temp.path())
            .db
            .semantic_constraints()
            .iter()
            .filter(|constraint| matches!(constraint.kind, ConstraintKind::FieldLoad { .. }))
            .count()
    };
    let (some, twice) = (field_loads(12), field_loads(24));
    assert!(
        twice <= 2 * some,
        "{some} loads for 12 packages, {twice} for 24"
    );
}

#[test]
fn private_members_with_identical_spans_across_packages_and_installations_compose() {
    let temp = tempfile::tempdir().expect("tempdir");
    let write = |path: &str, text: &str| {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    };
    // Both installations place `class Box { #p() ... }` at the exact same byte offsets.
    let pkg_src_v1 = "class Box {\n  #p() { return 1; }\n  run() { return this.#p(); }\n}\nexport function runBox() { return new Box().run(); }\n";
    let pkg_src_v2 = "class Box {\n  #p() { return 2; }\n  run() { return this.#p(); }\n}\nexport function runBox() { return new Box().run(); }\n";
    write("package.json", r#"{"name":"app","type":"module"}"#);
    write(
        "main.mjs",
        "import { runBox } from \"pkga\";\n\
         import { runB } from \"pkgb\";\n\
         runBox();\n\
         runB();\n",
    );
    write(
        "node_modules/pkga/package.json",
        r#"{"name":"pkga","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    write("node_modules/pkga/index.mjs", pkg_src_v1);
    write(
        "node_modules/pkgb/package.json",
        r#"{"name":"pkgb","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    write(
        "node_modules/pkgb/index.mjs",
        "import { runBox } from \"pkga\";\n\
         export function runB() { return runBox(); }\n",
    );
    // Second independent installation of `pkga` nested under `pkgb` with identical source spans.
    write(
        "node_modules/pkgb/node_modules/pkga/package.json",
        r#"{"name":"pkga","version":"2.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    write("node_modules/pkgb/node_modules/pkga/index.mjs", pkg_src_v2);

    let whole = whole_program_answers(temp.path());
    let stitched = stitched_answers(temp.path()).expect("stitch the package graphs");
    assert!(!whole.is_empty());
    assert_answers_equal(&whole, &stitched);

    let private_offset = pkg_src_v1.find("this.#p()").expect("private call offset");
    let a_private = answer_in(&stitched, "node_modules/pkga:index.mjs", private_offset);
    assert_eq!(
        a_private.targets.len(),
        1,
        "pkga v1 private call: {a_private:?}"
    );
    assert!(
        a_private
            .targets
            .iter()
            .all(|t| t.starts_with("node_modules/pkga:index.mjs@")),
        "pkga v1 private call must not leak v2: {a_private:?}"
    );
    assert!(
        matches!(
            a_private.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..)
        ),
        "pkga v1 private call should stay exact: {a_private:?}"
    );

    let b_private = answer_in(
        &stitched,
        "node_modules/pkgb/node_modules/pkga:index.mjs",
        private_offset,
    );
    assert_eq!(
        b_private.targets.len(),
        1,
        "pkga v2 private call: {b_private:?}"
    );
    assert!(
        b_private
            .targets
            .iter()
            .all(|t| t.starts_with("node_modules/pkgb/node_modules/pkga:index.mjs@")),
        "pkga v2 private call must not leak v1: {b_private:?}"
    );
    assert!(
        matches!(
            b_private.claim,
            EdgeClaim::Exact(_) | EdgeClaim::ExactOpen(..)
        ),
        "pkga v2 private call should stay exact: {b_private:?}"
    );
}

#[test]
fn exported_table_dynamic_reads_and_forwarded_arguments_compose() {
    let temp = tempfile::tempdir().expect("tempdir");
    let write = |path: &str, text: &str| {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    };
    write("package.json", r#"{"name":"app","type":"module"}"#);
    let main_src = "import { handlers, forwardApply, forwardPositional } from \"tablelib\";\n\
         function extra() { return 3; }\n\
         export function run(k, i) {\n\
           handlers[k]();\n\
           const f = handlers[k];\n\
           f();\n\
           const [, entryFn] = Object.entries(handlers)[i];\n\
           entryFn();\n\
           forwardApply(extra);\n\
           forwardPositional(\"tag\", extra);\n\
         }\n";
    write("main.mjs", main_src);
    write(
        "node_modules/tablelib/package.json",
        r#"{"name":"tablelib","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    let lib_src = "function alpha() { return 1; }\n\
         function beta() { return 2; }\n\
         function invoke(fn) { return fn(); }\n\
         export const handlers = { alpha, beta };\n\
         export function forwardApply() { return invoke.apply(null, arguments); }\n\
         export function forwardPositional(tag) { return arguments[1](); }\n";
    write("node_modules/tablelib/index.mjs", lib_src);

    let whole = whole_program_answers(temp.path());
    let stitched = stitched_answers(temp.path()).expect("stitch the package graphs");
    assert!(!whole.is_empty());
    assert_answers_equal(&whole, &stitched);

    for needle in ["handlers[k]()", "f()", "entryFn()"] {
        let offset = main_src.find(needle).expect("callsite offset");
        let answer = answer_in(&stitched, ".:main.mjs", offset);
        assert!(
            answer.targets.iter().any(|t| t.ends_with("#alpha"))
                && answer.targets.iter().any(|t| t.ends_with("#beta")),
            "{needle} must reach both alpha and beta: {answer:?}"
        );
        assert!(
            matches!(answer.claim, EdgeClaim::Open(_)),
            "{needle} dynamic read must stay open: {answer:?}"
        );
    }

    let invoke_offset = lib_src.find("fn()").expect("invoke offset");
    let invoke_answer = answer_in(&stitched, "node_modules/tablelib:index.mjs", invoke_offset);
    assert!(
        invoke_answer.targets.iter().any(|t| t.ends_with("#extra")),
        "forwardApply must carry extra into invoke: {invoke_answer:?}"
    );
    let pos_offset = lib_src.find("arguments[1]()").expect("positional offset");
    let pos_answer = answer_in(&stitched, "node_modules/tablelib:index.mjs", pos_offset);
    assert!(
        pos_answer.targets.iter().any(|t| t.ends_with("#extra")),
        "forwardPositional must carry extra into arguments[1](): {pos_answer:?}"
    );
}

#[test]
fn exported_table_variants_descriptors_and_forwarded_calls_compose() {
    let temp = tempfile::tempdir().expect("tempdir");
    let write = |path: &str, text: &str| {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    };
    write("package.json", r#"{"name":"app","type":"module"}"#);
    let main_src = "\
import { handlers, fnTable, descTable, single, withProto, mapTable, secretBox, transitive } from \"tablelib\";
function localOnly() { return 99; }
export function run(k, i) {
  fnTable[k]();
  const ff = fnTable[k];
  ff();
  const [, fg] = Object.entries(fnTable)[i];
  fg();
  fnTable.alpha();

  const forwarded = handlers[k];
  forwarded.call(null);
  forwarded.apply(null, []);

  descTable[k]();
  const df = descTable[k];
  df();
  const [, dg] = Object.entries(descTable)[i];
  dg();

  single[k]();
  withProto[k]();
  const [, ownEntry] = Object.entries(withProto)[i];
  ownEntry();
  mapTable[k]();
  secretBox[k]();
  transitive[k]();
  handlers.alpha();
  localOnly();
}
";
    write("main.mjs", main_src);
    write(
        "node_modules/tablelib/package.json",
        r#"{"name":"tablelib","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    write(
        "node_modules/tablelib/index.mjs",
        "\
import { gamma, delta } from \"leafpkg\";
function alpha() { return 1; }
function beta() { return 2; }
export const handlers = { alpha, beta };
export function fnTable() { return 0; }
fnTable.alpha = alpha;
fnTable.beta = beta;
export const descTable = {};
descTable.alpha = alpha;
Object.defineProperties(descTable, { [globalThis.k]: { value: beta, enumerable: true } });
export const single = { alpha };
const proto = { inherited: beta };
export const withProto = Object.create(proto);
withProto.own = alpha;
export const mapTable = new Map([[\"a\", alpha]]);
class SecretBox {
  #hidden = alpha;
  pub = beta;
}
export const secretBox = new SecretBox();
export const transitive = { gamma, delta };
",
    );
    write(
        "node_modules/leafpkg/package.json",
        r#"{"name":"leafpkg","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
    );
    write(
        "node_modules/leafpkg/index.mjs",
        "export function gamma() { return 3; }\nexport function delta() { return 4; }\n",
    );

    let whole = whole_program_answers(temp.path());
    let stitched = stitched_answers(temp.path()).expect("stitch the package graphs");
    assert!(!whole.is_empty());
    assert_answers_equal(&whole, &stitched);

    let targets_at = |needle: &str| {
        let offset = main_src
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle}"));
        answer_in(&stitched, ".:main.mjs", offset)
    };

    // Exported function-as-table across all three dynamic forms + fixed-key control.
    for needle in ["fnTable[k]()", "ff()", "fg()"] {
        let answer = targets_at(needle);
        assert!(
            answer.targets.iter().any(|t| t.ends_with("#alpha"))
                && answer.targets.iter().any(|t| t.ends_with("#beta")),
            "{needle} must reach alpha and beta: {answer:?}"
        );
        assert!(
            matches!(answer.claim, EdgeClaim::Open(_)),
            "{needle} must stay Open: {answer:?}"
        );
    }
    let fn_fixed = targets_at("fnTable.alpha()");
    assert!(
        fn_fixed.targets.iter().any(|t| t.ends_with("#alpha"))
            && !fn_fixed.targets.iter().any(|t| t.ends_with("#beta")),
        "fnTable.alpha() must reach only alpha: {fn_fixed:?}"
    );

    // Computed Object.defineProperties descriptor across packages.
    // The property installed under a computed key has no name to import.
    for needle in ["descTable[k]()", "df()", "dg()"] {
        let answer = targets_at(needle);
        assert!(
            answer.targets.iter().any(|t| t.ends_with("#alpha")),
            "{needle} must reach alpha: {answer:?}"
        );
        assert!(
            matches!(answer.claim, EdgeClaim::Open(_)),
            "{needle} must stay Open: {answer:?}"
        );
    }

    // Singleton table stays Open.
    let single_ans = targets_at("single[k]()");
    assert!(
        single_ans.targets.iter().any(|t| t.ends_with("#alpha"))
            && matches!(single_ans.claim, EdgeClaim::Open(_)),
        "single[k]() must reach alpha and stay Open: {single_ans:?}"
    );

    // A table is an object's own properties, however it is read.
    let proto_dyn = targets_at("withProto[k]()");
    assert!(
        proto_dyn.targets.iter().any(|t| t.ends_with("#alpha"))
            && !proto_dyn.targets.iter().any(|t| t.ends_with("#beta")),
        "withProto[k]() must reach own alpha, not inherited beta: {proto_dyn:?}"
    );
    let own_only = targets_at("ownEntry()");
    assert!(
        own_only.targets.iter().any(|t| t.ends_with("#alpha"))
            && !own_only.targets.iter().any(|t| t.ends_with("#beta")),
        "Object.entries(withProto) must reach own alpha and never prototype beta: {own_only:?}"
    );

    // No Map entry leakage or private field exposure.
    let map_ans = targets_at("mapTable[k]()");
    assert!(
        !map_ans.targets.iter().any(|t| t.ends_with("#alpha")),
        "mapTable[k]() must not leak Map entries: {map_ans:?}"
    );
    let secret_ans = targets_at("secretBox[k]()");
    assert!(
        secret_ans.targets.is_empty(),
        "an instance of another package's class is no table: {secret_ans:?}"
    );

    // Transitive 3-package table (leafpkg -> tablelib -> app).
    let trans_ans = targets_at("transitive[k]()");
    assert!(
        trans_ans.targets.iter().any(|t| t.ends_with("#gamma"))
            && trans_ans.targets.iter().any(|t| t.ends_with("#delta"))
            && matches!(trans_ans.claim, EdgeClaim::Open(_)),
        "transitive[k]() must reach gamma and delta Open: {trans_ans:?}"
    );

    // Fixed-key and unrelated local exact controls.
    let fixed_ans = targets_at("handlers.alpha()");
    assert!(
        fixed_ans.targets.iter().any(|t| t.ends_with("#alpha"))
            && !fixed_ans.targets.iter().any(|t| t.ends_with("#beta")),
        "handlers.alpha() must reach only alpha: {fixed_ans:?}"
    );
    let local_ans = targets_at("localOnly();");
    assert_eq!(local_ans.targets.len(), 1);
    assert!(
        matches!(local_ans.claim, EdgeClaim::Exact(_)),
        "unrelated local call must stay Exact: {local_ans:?}"
    );

    // Only the graph solve knows the functions of another package's table, so
    // a forwarded call of one stays open and names none.
    for needle in ["forwarded.call(null)", "forwarded.apply(null, [])"] {
        let answer = targets_at(needle);
        assert!(
            answer.targets.is_empty() && !matches!(answer.claim, EdgeClaim::Exact(_)),
            "{needle} must stay open: {answer:?}"
        );
    }
}
