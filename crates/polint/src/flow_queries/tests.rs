use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;

use crate::analysis_kernel::package_graphs::take_package_graph_run_stats_for_test;
use crate::analysis_kernel::{AnalysisKernel, KernelInput};
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::semantic_graph::store::SemanticGraphOutput;
use crate::analysis_neutral::taint::ir::{FlowFunction, FlowProgram, Pos};
use crate::analysis_neutral::taint::models::Place;
use crate::analysis_neutral::taint::solver::{self, SinkSpec, SourceSpec};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::core::AnalysisDb;
use crate::flow_queries::{DEADLINE, Models, query, sdk_flow, solve};
use crate::sdk::dataflow::{
    Flow, FlowAnswer, FlowPrecision, FlowSink, FlowSource, FlowSpec, FlowUnknown,
};

/// Small programs with what is true of them and what the analysis says:
/// `=== name | truth | answer`, then the program, or `--- path` before each of
/// its files. A program of one file starts with [`HEAD`]. Some titles end with
/// the first flow's sink argument and the places it names where a value leaves.
const PROGRAMS: &str = include_str!("programs.txt");

const HEAD: &str = "import { exec } from \"child_process\";
export function input(): string { return process.argv[2]; }
declare const outside: any;
";

/// The same for pages, asked which text of the page's address reaches a place of
/// the page. A program of one file starts with [`PAGE_HEAD`].
const PAGE_PROGRAMS: &str = include_str!("page_programs.txt");

const PAGE_HEAD: &str =
    "import { useActionState, useMemo, useState, useSyncExternalStore } from \"react\";
import { useQuery } from \"@tanstack/react-query\";
import { Link, useLocation, useNavigate, useParams, useSearchParams } from \"react-router-dom\";
import { createClient } from \"@oaiz/sdk\";
const client = createClient({ app: \"a\", database: \"d\" });
const page = () => location.hash;
declare const outside: any;
";

/// The kinds of the places a page puts a value in.
const PAGE_SINKS: [&str; 9] = [
    "link",
    "navigation",
    "resource",
    "html",
    "download",
    "storage",
    "oaiz_write",
    "oaiz_event",
    "oaiz_action",
];

struct Program {
    name: &'static str,
    truth: &'static str,
    answer: &'static str,
    detail: Option<&'static str>,
    files: Vec<(String, String)>,
}

fn programs(table: &'static str, first_file: &'static str, head: &'static str) -> Vec<Program> {
    let mut programs: Vec<Program> = Vec::new();
    for line in table.lines() {
        if let Some(title) = line.strip_prefix("=== ") {
            let parts: Vec<_> = title.split(" | ").collect();
            let [name, truth, answer, detail @ ..] = &parts[..] else {
                panic!("a title is `name | truth | answer`: {title}");
            };
            programs.push(Program {
                name,
                truth,
                answer,
                detail: detail.first().copied(),
                files: Vec::new(),
            });
            continue;
        }
        let files = &mut programs.last_mut().expect("a title comes first").files;
        if let Some(path) = line.strip_prefix("--- ") {
            files.push((path.to_string(), String::new()));
            continue;
        }
        if files.is_empty() {
            files.push((first_file.to_string(), head.to_string()));
        }
        let (_, text) = files.last_mut().expect("a file");
        text.push_str(line);
        text.push('\n');
    }
    programs
}

fn analyze(root: &Path, files: &[(String, String)]) -> AnalysisDb {
    analyze_with(root, files, &Cache::new("", false), &["dataflow"])
}

fn analyze_with(
    root: &Path,
    files: &[(String, String)],
    cache: &Cache,
    capabilities: &[&str],
) -> AnalysisDb {
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("make a folder");
        std::fs::write(path, text).expect("write a file");
    }
    let loaded = load_config(root).expect("config");
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache,
        config_digest: "config",
        rule_digest: "rules",
        plan: &AnalysisPlan::from_capability_names_for_test(capabilities),
        parallel: false,
    })
    .expect("the kernel runs")
    .db
}

fn ask(files: &[(String, String)], source: FlowSource, sink: FlowSink) -> FlowAnswer {
    ask_cleaned(files, source, sink, None)
}

fn ask_cleaned(
    files: &[(String, String)],
    source: FlowSource,
    sink: FlowSink,
    sanitizer: Option<&str>,
) -> FlowAnswer {
    let root = tempfile::tempdir().expect("a directory");
    let db = analyze(root.path(), files);
    let spec = FlowSpec::new().source(source).sink(sink);
    let spec = sanitizer.into_iter().fold(spec, FlowSpec::sanitizer);
    crate::flow_queries::flows(&db, &spec)
}

/// A flow's sink argument and the places it names where a value leaves.
fn detail(flow: &Flow) -> String {
    let mut text = match flow.sink_argument {
        Some(argument) => format!("argument {argument}"),
        None => "returned".to_string(),
    };
    for unknown in &flow.unknowns {
        if let FlowUnknown::LeavesProgram { line, callee, .. } = unknown {
            let callee = callee.as_deref().unwrap_or("the caller");
            text.push_str(&format!(", line {line} into {callee}"));
        }
    }
    text
}

/// The most certain flow, and `open` for an answer that is not complete.
fn summary(answer: &FlowAnswer) -> String {
    let flow = match answer.flows.iter().map(|flow| flow.precision).min() {
        None => "none",
        Some(FlowPrecision::Exact) => "exact",
        Some(FlowPrecision::Heuristic) => "heuristic",
        Some(_) => "conservative",
    };
    let open = if answer.is_complete() { "" } else { ", open" };
    format!("{flow}{open}")
}

#[test]
fn every_program_gets_its_answer_and_no_flow_is_lost_in_silence() {
    let wrong = wrong_programs(&[], |_| true);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The programs whose answer is another one than expected, with `beside` as more files.
pub(super) fn wrong_programs(
    beside: &[(String, String)],
    asked: impl Fn(&str) -> bool + Sync,
) -> Vec<String> {
    programs(PROGRAMS, "app.ts", HEAD)
        .par_iter()
        .filter(|program| asked(program.name))
        .filter_map(|program| {
            let source =
                if program.name.starts_with("request: ") || program.name.starts_with("origin: ") {
                    FlowSource::model("http_request")
                } else if program.name.starts_with("process: ") {
                    FlowSource::model("process_input")
                } else if program.name.starts_with("fill: ") {
                    FlowSource::call_argument_pointee("fill", 0)
                } else {
                    FlowSource::call_result("input")
                };
            // The name these programs give the function that cleans a value.
            let sanitizer = if program.name.starts_with("one of two: name") {
                Some("clean")
            } else {
                program
                    .name
                    .starts_with("one of two: ")
                    .then_some("sanitize")
            };
            let files = [&program.files, beside].concat();
            let answer = ask_cleaned(&files, source, FlowSink::model("exec"), sanitizer);
            differs(program, &answer)
        })
        .collect()
}

/// What is wrong with a program's answer, if anything.
fn differs(program: &Program, answer: &FlowAnswer) -> Option<String> {
    let summary = summary(answer);
    let honest = match program.truth {
        "flow" | "may flow" => summary != "none",
        "no flow" => answer.flows.is_empty(),
        truth => panic!("unknown truth `{truth}`"),
    };
    let detail = answer.flows.first().map(detail).unwrap_or_default();
    let expected = program.detail.is_none_or(|expected| expected == detail);
    (summary != program.answer || !honest || !expected).then(|| {
        format!(
            "{}: expected {} {}, got {summary} {detail}",
            program.name,
            program.answer,
            program.detail.unwrap_or_default()
        )
    })
}

#[test]
fn every_page_gets_its_answer_and_no_flow_is_lost_in_silence() {
    let wrong = wrong_pages(&[], |_| true);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The pages whose answer is another one than expected, with `beside` as more files.
pub(super) fn wrong_pages(
    beside: &[(String, String)],
    asked: impl Fn(&str) -> bool + Sync,
) -> Vec<String> {
    programs(PAGE_PROGRAMS, "app.tsx", PAGE_HEAD)
        .par_iter()
        .filter(|program| asked(program.name))
        .filter_map(|program| {
            let root = tempfile::tempdir().expect("a directory");
            let db = analyze(root.path(), &[&program.files, beside].concat());
            // What the client of a program reads, or the address of the page.
            let source = match program.name.starts_with("read: ") {
                true => "oaiz_read",
                false if program.name.starts_with("typed: ") => "form_input",
                false => "page_url",
            };
            let spec = FlowSpec::new().source(FlowSource::model(source));
            let spec = PAGE_SINKS
                .into_iter()
                .fold(spec, |spec, kind| spec.sink(FlowSink::model(kind)));
            differs(program, &crate::flow_queries::flows(&db, &spec))
        })
        .collect()
}

/// One kind of source and one of sink, so that no other sink can hide the answer.
#[test]
fn what_can_be_replaced_or_comes_from_a_hook_is_never_certain() {
    let exact = [
        "<a href={location.hash}/>",
        "<a {...rest} href={location.hash}/>",
        "<p><a href={location.hash} title=\"x\"/></p>",
    ];
    let possible = [
        "<a href={location.hash} {...rest}/>",
        "<a href={location.hash} href=\"/safe\"/>",
        "<a href={useParams().to}/>",
        "<a href={useSearchParams() as any}/>",
        "<a href={useLocation().hash}/>",
        "<a href={useLocation().pathname}/>",
    ];
    let other = [
        "<a href={useLocation().state.to}/>",
        "<a href={useLocation().key}/>",
    ];
    let ask = |tag: &str| {
        let text = format!("{PAGE_HEAD}export function A(rest: any) {{ page(); return {tag}; }}\n");
        let files = [("app.tsx".to_string(), text)];
        let answer = ask(
            &files,
            FlowSource::model("page_url"),
            FlowSink::model("link"),
        );
        summary(&answer)
    };
    for (tags, expected) in [
        (&exact[..], "exact"),
        (&possible, "conservative"),
        (&other, "none, open"),
    ] {
        for tag in tags {
            assert_eq!(ask(tag), expected, "{tag}");
        }
    }
}

/// What a call of a hook gives is certain. That it is the address of the page is not.
#[test]
fn a_hook_is_certain_by_its_name_and_only_possible_by_its_kind() {
    for hook in ["useParams", "useSearchParams", "useLocation"] {
        let read = match hook {
            "useLocation" => "useLocation().hash".to_string(),
            _ => format!("{hook}() as any"),
        };
        let text =
            format!("{PAGE_HEAD}export function A() {{ page(); return <a href={{{read}}}/>; }}\n");
        let files = [("app.tsx".to_string(), text)];
        for (source, expected) in [
            (FlowSource::call_result(hook), "exact"),
            (FlowSource::model("page_url"), "conservative"),
        ] {
            let answer = ask(&files, source, FlowSink::model("link"));
            assert_eq!(summary(&answer), expected, "{hook}");
        }
    }
}

/// A name can be missing for any reason. What is found or open with it is not called
/// complete without it.
#[test]
fn nothing_is_lost_in_silence_when_the_library_names_are_missing() {
    let silent: Vec<&str> = programs(PAGE_PROGRAMS, "app.tsx", PAGE_HEAD)
        .par_iter()
        .filter(|program| program.answer != "none")
        .filter(|program| {
            !["read: ", "typed: "]
                .iter()
                .any(|it| program.name.starts_with(it))
        })
        .filter(|program| {
            let root = tempfile::tempdir().expect("a directory");
            let mut db = analyze(root.path(), &program.files);
            db.replace_semantic_graph_facts(SemanticGraphOutput::empty())
                .expect("no graph");
            assert!(db.library_calls().is_empty());
            let spec = FlowSpec::new().source(FlowSource::model("page_url"));
            let spec = PAGE_SINKS
                .into_iter()
                .fold(spec, |spec, kind| spec.sink(FlowSink::model(kind)));
            summary(&crate::flow_queries::flows(&db, &spec)) == "none"
        })
        .map(|program| program.name)
        .collect();
    assert!(silent.is_empty(), "{}", silent.join("\n"));
}

/// A rule that reads the call graph gets the same answer whether or not another rule
/// asks for flows, also from a cache the other run wrote, and the other way round.
#[test]
fn flow_names_do_not_change_the_call_graph() {
    let text = format!(
        "{PAGE_HEAD}export function A() {{
            const [row, setRow] = useState<any>(() => first());
            const go = useNavigate();
            const load = async () => {{
                setRow((old: any) => next(old));
                const found = await client.from(\"t\").select(\"a\").eq(\"a\", 1).single();
                await client.files.upload(\"a\", found.data);
                (client.files as any).mine = first; (client.files as any).mine();
                go(page()); setRow(found.data);
            }};
            return <><input onChange={{setRow}} onClick={{load}}/><a href={{row.site}}/></>;
        }}
        function first() {{ return {{}}; }} function next(old: any) {{ return old; }}\n"
    );
    let calls = |db: &AnalysisDb| {
        let key = |id| db.resolve_stable_key(id).to_string();
        let sites = db.call_sites().iter();
        let sites: BTreeMap<_, _> = sites.map(|site| (site.id, key(site.stable_key))).collect();
        let functions = db.functions().iter();
        let names: BTreeMap<_, _> = functions.map(|it| (it.id, it.name.clone())).collect();
        let mut rows: Vec<_> = db
            .refined_call_edges()
            .iter()
            .map(|edge| {
                let function = edge.target_function.map(|id| names[&id].clone());
                let target = function.or(edge.synthetic_target.clone());
                let target = target.unwrap_or_default();
                let site = sites[&edge.site].clone();
                let why = (edge.reason, edge.precision, edge.status);
                (site, target, edge.evidence.clone(), why)
            })
            .collect();
        rows.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
        rows.dedup();
        rows
    };
    let flows = |db: &AnalysisDb| {
        let ask = |source, sink| {
            let spec = FlowSpec::new().source(FlowSource::model(source));
            let spec = spec.sink(FlowSink::model(sink));
            crate::flow_queries::flows(db, &spec).flows.len()
        };
        [ask("oaiz_read", "link"), ask("page_url", "navigation")]
    };
    let mut seen = Vec::new();
    for (stored, order) in [
        (false, [false, true, false, true]),
        (false, [true, false, true, false]),
        (true, [false, true, false, true]),
    ] {
        let config = format!("[languages.ts]\npackage_graphs = {stored}\n");
        let files = [
            (".polint.toml".to_string(), config),
            ("app.tsx".to_string(), text.clone()),
        ];
        let root = tempfile::tempdir().expect("a directory");
        let cache = Cache::new(root.path().join("cache"), true);
        for asks in order {
            let plan: &[&str] = if asks {
                &["call_graph", "dataflow"]
            } else {
                &["call_graph"]
            };
            let db = analyze_with(root.path(), &files, &cache, plan);
            assert_eq!(!db.library_calls().is_empty(), asks);
            if asks {
                assert_eq!(flows(&db), [1, 1]);
            }
            seen.push(calls(&db));
        }
    }
    assert!(seen[0].iter().any(|row| row.1.ends_with("client.from")));
    assert!(!seen[0].iter().any(|row| row.1.starts_with("react#state")));
    for other in &seen[1..] {
        assert_eq!(&seen[0], other);
    }
}

/// The same where the run may use stored graphs of packages, which do not have the
/// names. Whether a call-graph rule runs too decides which files are read then, but no
/// flow may be missing from an answer that calls itself complete.
#[test]
fn stored_package_graphs_lose_no_flow_in_silence() {
    let text = format!(
        "{PAGE_HEAD}export function A() {{
            const [row, setRow] = useState<any>(null);
            const load = async () => {{
                const found = await client.from(\"t\").select(\"a\").eq(\"a\", 1).single();
                setRow(found.data);
            }};
            page();
            return <button onClick={{load}}><a href={{row.site}}/></button>;
        }}\n"
    );
    let client = "class Query { select() { return this; } eq() { return this; }
        async single() { return { data: (await fetch('/q')).json() }; } }
        export function createClient() { return { from: () => new Query() }; }\n";
    let manifest =
        r#"{"name":"@oaiz/sdk","version":"1.0.0","type":"module","exports":"./index.js"}"#;
    let installed = [
        (
            "node_modules/@oaiz/sdk/package.json".to_string(),
            manifest.to_string(),
        ),
        (
            "node_modules/@oaiz/sdk/index.js".to_string(),
            client.to_string(),
        ),
    ];
    for (has_client, stored) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut files = vec![
            (
                ".polint.toml".to_string(),
                format!("[languages.ts]\npackage_graphs = {stored}\n"),
            ),
            ("app.tsx".to_string(), text.clone()),
        ];
        if has_client {
            files.extend(installed.clone());
        }
        let mut answers = Vec::new();
        for plan in [&["dataflow"][..], &["dataflow", "call_graph"]] {
            let root = tempfile::tempdir().expect("a directory");
            let cache = Cache::new(root.path().join("cache"), true);
            let db = analyze_with(root.path(), &files, &cache, plan);
            let spec = FlowSpec::new().source(FlowSource::model("oaiz_read"));
            let spec = spec.sink(FlowSink::model("link"));
            answers.push(summary(&crate::flow_queries::flows(&db, &spec)));
        }
        assert!(
            !answers.contains(&"none".to_string()),
            "{has_client} {stored}"
        );
        assert_eq!(answers[0], answers[1], "{has_client} {stored}");
    }
}

/// Only a program that imports a library whose calls get such names is analysed as a
/// whole for them, also when only a package of it does. Any other uses the stored
/// graphs of its packages.
#[test]
fn only_a_program_with_flow_names_leaves_out_its_stored_graphs() {
    let app = "import { notes } from \"notes\";
export async function go() { const found = await notes(); location.href = found.data.site; }
go();\n";
    let with_client = "import { createClient } from \"@oaiz/sdk\";
const client = createClient({});
export function notes() { return client.from(\"t\").select(\"a\").single(); }\n";
    let without = "export async function notes() { return { data: { site: \"/x\" } }; }\n";
    let manifest = r#"{"name":"notes","version":"1.0.0","type":"module","exports":"./index.js"}"#;
    for (package, whole, expected) in [
        (with_client, true, "conservative, open"),
        (without, false, "none, open"),
    ] {
        let config =
            "[languages.ts]\npackage_graphs = true\nentries = [\"app.ts\"]\nloader = \"node\"\n";
        let files = [
            (".polint.toml", config),
            ("app.ts", app),
            ("node_modules/notes/package.json", manifest),
            ("node_modules/notes/index.js", package),
        ];
        let files = files.map(|(path, text)| (path.to_string(), text.to_string()));
        for plan in [&["dataflow"][..], &["dataflow", "call_graph"]] {
            let root = tempfile::tempdir().expect("a directory");
            let cache = Cache::new(root.path().join("cache"), true);
            let _ = take_package_graph_run_stats_for_test();
            let db = analyze_with(root.path(), &files, &cache, plan);
            let built = take_package_graph_run_stats_for_test().builds > 0;
            let stores = !whole && plan.contains(&"call_graph");
            assert_eq!(built, stores, "{package}");
            let spec = FlowSpec::new().source(FlowSource::model("oaiz_read"));
            let spec = spec.sink(FlowSink::model("navigation"));
            let answer = summary(&crate::flow_queries::flows(&db, &spec));
            assert_eq!(answer, expected, "{package}");
        }
    }
}

/// A state that is only called stays closed whatever another file has at the same
/// place in its text.
#[test]
fn a_state_does_not_depend_on_what_stands_at_its_place_in_another_file() {
    let call = "useState(\"/x\")";
    let app = format!(
        "import {{ useState }} from \"react\";
export function A() {{ const [to, setTo] = {call};
    return <button onClick={{() => setTo(\"/y\")}}><a href={{to}}/></button>; }}
export const page = () => location.hash; page();\n"
    );
    let at = app.find(call).expect("the call");
    let read = "export const got = ";
    let other = format!("{}{read}load(\"/abcde\").b;\n", " ".repeat(at - read.len()));
    assert_eq!(other.find("load"), Some(at));
    assert_eq!(other.find(".b"), Some(at + call.len()));
    let ask = |other: Option<String>| {
        let mut files = vec![("a.tsx".to_string(), app.clone())];
        files.extend(other.map(|text| ("b.ts".to_string(), text)));
        let source = FlowSource::model("page_url");
        summary(&ask(&files, source, FlowSink::model("link")))
    };
    assert_eq!(ask(None), "none");
    assert_eq!(ask(Some(other.clone())), "none");
    assert_eq!(ask(Some(format!(" {other}"))), "none");
}

/// How a program calls a function a model names, and the import it needs.
fn written(name: &str, at: usize) -> (String, String) {
    match name.split_once('#') {
        Some(("jsx", place)) => (String::new(), place.to_string()),
        Some((module, member)) => (
            format!("import * as m{at} from \"node:{module}\";"),
            format!("m{at}.{member}"),
        ),
        None => (String::new(), name.to_string()),
    }
}

/// One line per call, `input()` where `argument` says, asked for `sink`.
fn lines_with_a_flow(lines: &[String], sink: FlowSink) -> Vec<usize> {
    let text = format!("{HEAD}{}\n", lines.join("\n"));
    let answer = ask(
        &[("app.tsx".to_string(), text)],
        FlowSource::call_result("input"),
        sink,
    );
    let first = HEAD.lines().count();
    let mut found: Vec<usize> = answer
        .flows
        .iter()
        .map(|flow| flow.sink.line as usize - 1 - first)
        .collect();
    found.dedup();
    found
}

#[test]
fn every_built_in_sink_gets_each_of_its_arguments() {
    let root = tempfile::tempdir().expect("a directory");
    let models = crate::ts::flow::load_flow_models(root.path()).models;
    let mut kinds: Vec<&str> = models.sinks.iter().map(|sink| sink.kind.as_str()).collect();
    kinds.dedup();
    kinds.sort_unstable();
    kinds.dedup();
    assert_eq!(
        kinds,
        [
            "code",
            "download",
            "exec",
            "file",
            "html",
            "link",
            "log",
            "navigation",
            "oaiz_action",
            "oaiz_event",
            "oaiz_write",
            "resource",
            "storage",
            "url"
        ]
    );
    for kind in kinds {
        let mut lines = Vec::new();
        for sink in models.sinks.iter().filter(|sink| sink.kind == kind) {
            let positions = if sink.arguments.is_empty() {
                vec![0, 1]
            } else {
                sink.arguments.clone()
            };
            let methods = sink.target.methods.iter().flat_map(|method| {
                let receivers = sink.target.receivers.iter();
                receivers.map(move |receiver| match receiver.as_str() {
                    "jsx" => format!("jsx#div.{method}"),
                    _ => format!("(outside() as any).{method}"),
                })
            });
            for name in sink.target.functions.iter().cloned().chain(methods) {
                for position in &positions {
                    let at = lines.len();
                    let (import, callee) = written(&name, at);
                    let before = "\"x\", ".repeat(usize::from(*position));
                    let use_ = match callee.strip_suffix('=') {
                        // An attribute of a tag is named with the tag.
                        Some(place) if import.is_empty() && !name.contains('#') => {
                            if *position > 0 {
                                continue;
                            }
                            format!("{place} = input();")
                        }
                        Some(place) => {
                            if *position > 0 {
                                continue;
                            }
                            let (tag, attribute) = place.rsplit_once('.').expect("a tag");
                            format!("return <{tag} {attribute}={{input()}} />;")
                        }
                        None => format!("{callee}({before}input());"),
                    };
                    lines.push(format!("{import} export function a{at}() {{ {use_} }}"));
                }
            }
        }
        let every: Vec<usize> = (0..lines.len()).collect();
        assert_eq!(
            lines_with_a_flow(&lines, FlowSink::model(kind)),
            every,
            "{kind}"
        );
    }
}

#[test]
fn every_built_in_function_keeps_or_drops_the_value_as_its_model_says() {
    let root = tempfile::tempdir().expect("a directory");
    let models = crate::ts::flow::load_flow_models(root.path()).models;
    let mut lines = Vec::new();
    let mut keeps = Vec::new();
    let mut add =
        |target: &crate::analysis_neutral::taint::models::Target, given: bool, kept: bool| {
            // A computed name can only be called on an object, as the page programs do.
            let functions = target.functions.iter();
            for name in functions.filter(|name| !name.ends_with(".[key]")) {
                let at = lines.len();
                let (import, callee) = written(name, at);
                lines.push(format!(
                    "{import} export function a{at}() {{ exec(String({callee}(input()))); }}"
                ));
                keeps.push(given);
            }
            if target.receivers.contains("?") {
                for method in &target.methods {
                    let at = lines.len();
                    lines.push(format!(
                        "export function a{at}() {{ exec(String(input().{method}(\"x\"))); }}"
                    ));
                    keeps.push(kept);
                }
            }
        };
    for propagator in &models.propagators {
        // A function that keeps its receiver drops what it is given.
        let receiver = Place::Named("receiver".to_string());
        add(&propagator.target, propagator.from != receiver, true);
    }
    let opaque = models.opaque.iter().map(|model| &model.target);
    for target in models.sanitizers.iter().chain(opaque) {
        add(target, false, false);
    }
    let kept: Vec<usize> = (0..lines.len()).filter(|at| keeps[*at]).collect();
    assert_eq!(lines_with_a_flow(&lines, FlowSink::model("exec")), kept);
}

#[test]
fn every_built_in_source_is_recognised() {
    let root = tempfile::tempdir().expect("a directory");
    let models = crate::ts::flow::load_flow_models(root.path()).models;
    let mut lines = vec![
        "import { exec } from \"child_process\"; import * as express from \"express\"; \
         import * as http from \"node:http\"; import * as process_ from \"node:process\"; \
         import * as router from \"react-router-dom\"; import * as router_ from \"react-router\"; \
         import * as sdk from \"@oaiz/sdk\"; \
         import * as react from \"react\";"
            .to_string(),
    ];
    for source in &models.sources {
        let mut add = |parameter: &str, read: String| {
            let at = lines.len();
            lines.push(format!(
                "export async function a{at}({parameter}) {{ exec(await {read}); }}"
            ));
        };
        let typed = |ty: &str| format!("q: {}", ty.replace('#', "."));
        if let Some(ty) = &source.parameter_type {
            for field in &source.fields {
                add(&typed(ty), format!("q.{field}"));
            }
        }
        for ty in &source.target.receivers {
            for method in &source.target.methods {
                add(&typed(ty), format!("q.{method}(\"x\")"));
            }
        }
        for name in &source.target.functions {
            let name = name.replace("process#", "process_.");
            let name = name.replace("@oaiz/sdk#", "sdk.");
            let name = name.replace("react-router-dom#", "router.");
            let name = name.replace("react-router#", "router_.");
            // A value that is read, or what a call gives.
            let called = name.starts_with("sdk.") || name == "FormData";
            let call = if called { "()" } else { "" };
            if source.fields.is_empty() {
                add("", format!("{name}{call}.x"));
            }
            for field in &source.fields {
                match field.strip_prefix("$given.") {
                    Some(field) => add("", format!("{name}.{field}")),
                    None => add("", format!("{name}().{field}")),
                }
            }
        }
    }
    let every: Vec<u32> = (2..=lines.len() as u32).collect();
    let answer = {
        let root = tempfile::tempdir().expect("a directory");
        let db = analyze(root.path(), &[("app.ts".to_string(), lines.join("\n"))]);
        crate::flow_queries::flows(
            &db,
            &FlowSpec::new()
                .source(FlowSource::model("http_request"))
                .source(FlowSource::model("process_input"))
                .source(FlowSource::model("page_url"))
                .source(FlowSource::model("oaiz_read"))
                .source(FlowSource::model("form_input"))
                .sink(FlowSink::model("exec")),
        )
    };
    let found: Vec<u32> = answer.flows.iter().map(|flow| flow.sink.line).collect();
    assert_eq!(found, every);
}

#[test]
fn sources_and_sinks_can_be_named_as_the_documentation_says() {
    let files = [(
        "store.ts".to_string(),
        "import type { Request } from \"express\";
export class Store { find(text: string) { return text; } }
export function byName(password: string) { new Store().find(password); }
export function local() { const apiKey = load(); new Store().find(apiKey); }
export function byType(q: Request) { new Store().find(q.query.a as string); }
export function byGlobal() { new Store().find(process.argv[2]); }
"
        .to_string(),
    )];
    let sink = || FlowSink::call_argument("Store.find", 0);
    let lines = |source: FlowSource, sink: FlowSink| {
        ask(&files, source, sink)
            .flows
            .iter()
            .map(|flow| flow.sink.line)
            .collect::<Vec<_>>()
    };
    assert_eq!(lines(FlowSource::named(["password"]), sink()), [3]);
    assert_eq!(lines(FlowSource::named(["apikey"]), sink()), [4]);
    assert_eq!(
        lines(FlowSource::parameter_of_type("express#Request"), sink()),
        [5]
    );
    assert_eq!(lines(FlowSource::call_result("process.argv"), sink()), [6]);
    assert_eq!(
        lines(
            FlowSource::named(["password"]),
            FlowSink::call_argument("store.ts#Store.find", 0)
        ),
        [3]
    );
    assert!(lines(FlowSource::named(["text"]), FlowSink::returned()).contains(&2));
}

/// A secret that is written out is one wherever its variable is read.
#[test]
fn a_constant_is_found_by_the_name_of_its_variable() {
    for text in [
        "const password = \"x\"; export function a() { exec(password); }",
        "let password = \"x\"; export function a() { exec(\"y\" + password); }",
        "export function a() { const password = \"x\"; return () => exec(password); }",
        "const password = process.env.WORD || \"x\"; export function a() { exec(password); }",
    ] {
        let files = [("app.ts".to_string(), format!("{HEAD}{text}\n"))];
        let answer = ask(
            &files,
            FlowSource::named(["password"]),
            FlowSink::model("exec"),
        );
        assert_eq!(answer.flows.len(), 1, "{text}");
    }
}

/// Functions that call each other in one cycle, each writing a module variable
/// of its own, like the cases of an interpreter.
fn interpreter(cases: usize) -> Vec<(String, String)> {
    let mut run = String::new();
    let mut table = String::from("export function run(node: any, input: any): any {\n");
    for case in 0..cases {
        run.push_str(&format!("import {{ step{case} }} from \"./step{case}\";\n"));
        table.push_str(&format!(
            "  if (node.kind === {case}) return step{case}(node, input);\n"
        ));
    }
    let mut files = vec![
        ("run.ts".to_string(), format!("{run}{table}}}\n")),
        (
            "app.ts".to_string(),
            format!(
                "import {{ run }} from \"./run\";\n{HEAD}run(outside, {{ value: input() }});\n"
            ),
        ),
    ];
    for case in 0..cases {
        files.push((
            format!("step{case}.ts"),
            format!(
                "import {{ run }} from \"./run\";\nlet last: any;\n\
                 export function step{case}(node: any, input: any): any {{\n  \
                 last = input.value;\n  \
                 return run(node.left, input) + run(node.right, input) + last;\n}}\n"
            ),
        ));
    }
    files
}

/// One file per case: a request handler that fills its own property of one
/// shared object, reached as `store` says, and one that reads it.
fn shared_store(cases: usize, store: &str) -> Vec<(String, String)> {
    let mut files = vec![(
        "store.ts".to_string(),
        "export const store: any = {};\nexport function current() { return store; }\n".to_string(),
    )];
    for case in 0..cases {
        files.push((
            format!("handler{case}.ts"),
            format!(
                "import {{ store, current }} from \"./store\";\n{HEAD}\
                 export function put() {{ {store}.name{case} = input(); }}\n\
                 export function get() {{ exec({store}.name{case}); }}\n"
            ),
        ));
    }
    files
}

/// Classes that all have a getter of one name, each read once.
fn shared_getter(cases: usize) -> Vec<(String, String)> {
    let mut text = HEAD.to_string();
    for case in 0..cases {
        text.push_str(&format!(
            "export class Card{case} {{ get title() {{ return input(); }} \
             show() {{ exec(this.title); }} }}\n"
        ));
    }
    vec![("app.ts".to_string(), text)]
}

/// One function with many sources, method calls and sinks.
fn large_function(cases: usize) -> Vec<(String, String)> {
    let mut text = format!("{HEAD}export function run() {{\n");
    for case in 0..cases {
        text.push_str(&format!(
            "  const text{case} = input();\n  exec(text{case}.trim());\n"
        ));
    }
    text.push_str("}\n");
    vec![("app.ts".to_string(), text)]
}

/// Functions that pass their own result to a sink.
fn self_recursive(cases: usize) -> Vec<(String, String)> {
    let mut text = HEAD.to_string();
    for case in 0..cases {
        text.push_str(&format!(
            "function walk{case}(value: any, left: number): any {{ \
             if (left > 0) exec(walk{case}(value, left - 1)); return value; }}\n\
             walk{case}(input(), 2);\n"
        ));
    }
    vec![("app.ts".to_string(), text)]
}

/// The work of one question about a program, and how many flows it finds.
fn work(files: &[(String, String)]) -> (u64, usize) {
    let root = tempfile::tempdir().expect("a directory");
    let db = analyze(root.path(), files);
    let spec = FlowSpec::new()
        .source(FlowSource::call_result("input"))
        .sink(FlowSink::model("exec"));
    let models = db.ts_flow_models().map(|loaded| &loaded.models);
    let external = models.map(Models::external).unwrap_or_default();
    let lowered = db.ts_flow_program();
    let query = query(&spec, models, Instant::now() + DEADLINE);
    let output = solve(lowered.program(), lowered.index(), &external, &query);
    (output.steps + output.visits, output.flows.len())
}

/// One component with many attributes that every page uses, and components that each
/// pass all they get to the next one.
#[test]
fn work_grows_no_faster_than_the_tags() {
    let row = |tags: usize| {
        let names: Vec<String> = (0..20).map(|at| format!("part{at}")).collect();
        let mut text = format!(
            "{HEAD}function Row({{ {} }}: any) {{ exec(part0); return <p>{{part1}}</p>; }}\n",
            names.join(", ")
        );
        for tag in 0..tags {
            let given: Vec<String> = names.iter().map(|it| format!("{it}={{input()}}")).collect();
            let given = given.join(" ");
            text.push_str(&format!(
                "export function Page{tag}() {{ return <Row {given} />; }}\n"
            ));
        }
        vec![("app.tsx".to_string(), text)]
    };
    let chain = |links: usize| {
        let mut text = format!("{HEAD}function Link0(props: any) {{ exec(props.to); }}\n");
        for link in 1..=links {
            let next = link - 1;
            text.push_str(&format!(
                "function Link{link}(props: any) {{ return <Link{next} {{...props}} />; }}\n"
            ));
        }
        text.push_str(&format!(
            "export function Page() {{ return <Link{links} to={{input()}} name=\"n\" />; }}\n"
        ));
        vec![("app.tsx".to_string(), text)]
    };
    type Files = dyn Fn(usize) -> Vec<(String, String)>;
    let shapes: [(&str, &Files); 2] = [("one component", &row), ("a chain of components", &chain)];
    for (shape, files) in shapes {
        let ((small, _), (large, found)) = (work(&files(25)), work(&files(100)));
        assert_eq!(found, 1, "{shape}");
        assert!(
            large < 5 * small,
            "{shape}: {small} for 25 tags, {large} for 100"
        );
    }
}

#[test]
fn work_grows_no_faster_than_the_program() {
    // Each shape with the flows each of its cases has.
    type Shape = (&'static str, fn(usize) -> Vec<(String, String)>, usize);
    let shapes: [Shape; 6] = [
        ("module variables a cycle writes", interpreter, 0),
        (
            "a store with a property per handler",
            |cases| shared_store(cases, "store"),
            1,
        ),
        (
            "a store behind a function",
            |cases| shared_store(cases, "current()"),
            0,
        ),
        ("getters of one name", shared_getter, 1),
        ("one large function", large_function, 1),
        ("functions that use their own result", self_recursive, 1),
    ];
    for (shape, files, flows) in shapes {
        let ((small, _), (large, found)) = (work(&files(15)), work(&files(60)));
        assert!(large > 60, "{shape}: every case gets the value");
        assert_eq!(found, 60 * flows, "{shape}");
        assert!(
            large < 5 * small,
            "{shape}: {small} for 15 cases, {large} for 60"
        );
    }
}

/// A call is matched by the names of each function it can reach, so a variable
/// that many functions are assigned to must not give each of them the name of
/// every place that reads it.
#[test]
fn names_grow_no_faster_than_the_program() {
    let names = |cases: usize| {
        let mut text = format!("{HEAD}let held: any;\n");
        for case in 0..cases {
            text.push_str(&format!(
                "function set{case}() {{ held = () => \"x\"; }}\n\
                 function get{case}() {{ const read{case} = held; exec(read{case}()); }}\n\
                 set{case}(); get{case}();\n"
            ));
        }
        let root = tempfile::tempdir().expect("a directory");
        let db = analyze(root.path(), &[("app.ts".to_string(), text)]);
        let lowered = db.ts_flow_program();
        let functions = &lowered.program().functions;
        functions
            .iter()
            .map(|function| function.written_names.len() + function.possible_names.len())
            .sum::<usize>()
    };
    let (small, large) = (names(15), names(60));
    assert!(small > 0);
    assert!(large < 5 * small, "{small} for 15 cases, {large} for 60");
}

#[test]
fn a_long_chain_of_calls_is_followed_down_and_up() {
    let links = 120;
    let mut text = HEAD.to_string();
    text.push_str("function down0(x: string) { exec(x); }\n");
    text.push_str("function up0() { return input(); }\n");
    for link in 1..=links {
        let next = link - 1;
        text.push_str(&format!(
            "function down{link}(x: string) {{ down{next}(x); }}\n"
        ));
        text.push_str(&format!("function up{link}() {{ return up{next}(); }}\n"));
    }
    text.push_str(&format!("down{links}(up{links}());\n"));
    let answer = ask(
        &[("app.ts".to_string(), text)],
        FlowSource::call_result("input"),
        FlowSink::model("exec"),
    );
    assert_eq!(summary(&answer), "exact");
}

#[test]
fn the_sink_argument_is_the_written_position() {
    for (call, position) in [
        ("exec(input())", 0),
        ("new Function(input())", 0),
        ("new Function(\"a\", input())", 1),
        ("Function(\"a\", input())", 1),
    ] {
        let kind = if call.starts_with("exec") {
            "exec"
        } else {
            "code"
        };
        let answer = ask(
            &[("app.ts".to_string(), format!("{HEAD}{call};\n"))],
            FlowSource::call_result("input"),
            FlowSink::model(kind),
        );
        let arguments: Vec<_> = answer.flows.iter().map(|flow| flow.sink_argument).collect();
        assert_eq!(arguments, [Some(position)], "{call}");
    }
}

#[test]
fn a_value_that_leaves_is_reported_once_for_each_outside_function_of_a_body() {
    let text = format!(
        "import {{ send, store }} from \"some-package\";\n{HEAD}\
         export function run() {{\n  const x = input();\n  \
         send(x);\n  send(x);\n  store(x);\n  exec(x + send(x));\n  return x;\n}}\n"
    );
    let answer = ask(
        &[("app.ts".to_string(), text)],
        FlowSource::call_result("input"),
        FlowSink::model("exec"),
    );
    let places = |unknowns: &[FlowUnknown]| {
        let mut places: Vec<_> = unknowns
            .iter()
            .filter_map(|unknown| match unknown {
                FlowUnknown::LeavesProgram { line, callee, .. } => {
                    Some((callee.clone().unwrap_or_default(), *line))
                }
                _ => None,
            })
            .collect();
        places.sort();
        places
    };
    let place = |name: &str, line| (format!("some-package#{name}"), line);
    let returned = (String::new(), 11);
    assert_eq!(
        places(&answer.unknowns),
        [returned.clone(), place("send", 7), place("store", 9)]
    );
    // A flow names every place it passes.
    let unknowns = &answer.flows[0].unknowns;
    assert_eq!(
        places(unknowns),
        [
            returned,
            place("send", 7),
            place("send", 8),
            place("send", 10),
            place("store", 9)
        ]
    );
}

#[test]
fn a_sink_that_is_a_function_of_the_language_matches() {
    for call in [
        "setTimeout",
        "process.nextTick",
        "Promise.resolve",
        "Object.freeze",
    ] {
        let answer = ask(
            &[("app.ts".to_string(), format!("{HEAD}{call}(input(), 1);\n"))],
            FlowSource::call_result("input"),
            FlowSink::call(call),
        );
        let arguments: Vec<_> = answer.flows.iter().map(|flow| flow.sink_argument).collect();
        assert_eq!(arguments, [Some(0)], "{call}");
    }
}

#[test]
fn a_new_object_is_no_argument_of_its_constructor() {
    for text in [
        "class Card { title: any; constructor() { this.title = input(); } }\nnew Card();\n",
        "class Card { title: any; }\nconst card = new Card(); card.title = input();\n",
    ] {
        let answer = ask(
            &[("app.ts".to_string(), format!("{HEAD}{text}"))],
            FlowSource::call_result("input"),
            FlowSink::call("Card"),
        );
        assert!(answer.flows.is_empty(), "{text}");
    }
}

#[test]
fn a_callback_parameter_is_counted_as_written() {
    for (callback, used) in [
        ("(first, second) => exec(first)", 0),
        ("(first, second) => exec(second)", 1),
        ("function (first: any, second: any) { exec(first); }", 0),
        ("named", 1),
    ] {
        let text = format!(
            "{HEAD}declare function load(done: any): void;\n\
             function named(first: any, second: any) {{ exec(second); }}\n\
             load({callback});\n"
        );
        for parameter in [0, 1] {
            let answer = ask(
                &[("app.ts".to_string(), text.clone())],
                FlowSource::callback_parameter("load", 0, parameter),
                FlowSink::model("exec"),
            );
            let found = usize::from(parameter == used);
            assert_eq!(
                answer.flows.len(),
                found,
                "{callback}, parameter {parameter}"
            );
        }
    }
    let text = format!(
        "{HEAD}declare function load(done: any): void;\n\
         export function run(done: any) {{ load(done); }}\n"
    );
    let answer = ask(
        &[("app.ts".to_string(), text)],
        FlowSource::callback_parameter("load", 0, 0),
        FlowSink::model("exec"),
    );
    assert!(!answer.is_complete(), "the callback is not in the program");
}

#[test]
fn a_kind_without_a_model_is_named() {
    let files = [(
        "app.ts".to_string(),
        "export function find(db: any, req: any, res: any) { \
         db.query(\"select \" + req.query.name); }\n"
            .to_string(),
    )];
    let missing = |kind: &str| FlowUnknown::NoModel {
        kind: kind.to_string(),
    };
    let answer = ask(
        &files,
        FlowSource::model("http_request"),
        FlowSink::model("sql"),
    );
    assert_eq!(answer.unknowns, [missing("sql")]);
    let answer = ask(
        &files,
        FlowSource::model("message_payload"),
        FlowSink::model("exec"),
    );
    assert!(answer.unknowns.contains(&missing("message_payload")));
    assert!(!answer.is_complete());
}

#[test]
fn values_of_the_process_are_sources_however_they_are_read() {
    let lines = [
        "exec(process.env.NAME!.trim());",
        "exec(process.argv[2].slice(1));",
        "exec(env.NAME!);",
        "exec(env.NAME!.trim());",
        "exec(argv[2]);",
        "const { NAME } = env; exec(NAME!);",
        "exec(node.env.NAME!);",
    ];
    for line in lines {
        let text = format!(
            "import {{ exec }} from \"child_process\";\n\
             import {{ env, argv }} from \"node:process\";\n\
             import * as node from \"process\";\n{line}\n"
        );
        let answer = ask(
            &[("app.ts".to_string(), text)],
            FlowSource::model("process_input"),
            FlowSink::model("exec"),
        );
        assert_eq!(answer.flows.len(), 1, "{line}");
    }
}

#[test]
fn a_method_of_a_guessed_request_is_a_guess() {
    let ask = |text: &str| {
        let text = format!("{HEAD}{text}");
        summary(&ask(
            &[("app.ts".to_string(), text)],
            FlowSource::model("http_request"),
            FlowSink::model("exec"),
        ))
    };
    let guessed = "export function handle(req: any, res: any) { exec(req.get(\"name\")); }\n";
    assert!(ask(guessed).starts_with("heuristic"));
    let written = "import { Request } from \"express\";\n\
                   export function handle(r: Request) { exec(r.get(\"name\")!); }\n";
    assert!(ask(written).starts_with("conservative"));
}

#[test]
fn bodies_without_a_file_are_left_out_of_a_path() {
    let mut program = FlowProgram::default();
    for file in ["app.go", ""] {
        program.add(FlowFunction {
            name: format!("body of {file}"),
            file: file.to_string(),
            ..FlowFunction::default()
        });
    }
    let at = |line| Pos {
        line,
        ..Pos::default()
    };
    let flow = solver::Flow {
        source: SourceSpec::UnknownOrigin,
        source_function: 0,
        source_pos: at(1),
        sink: SinkSpec::Return,
        sink_function: 0,
        sink_pos: at(3),
        sink_argument: None,
        steps: vec![(0, at(1)), (1, at(2)), (0, at(3))],
        precision: solver::Precision::Exact,
        unknowns: std::collections::BTreeSet::new(),
    };
    let flow = sdk_flow(&program, &std::collections::BTreeMap::new(), &flow);
    assert_eq!(flow.steps.len(), 2);
}

#[test]
fn a_callback_a_spread_can_move_is_only_a_possible_source() {
    for (arguments, precision) in [
        ("(a: any) => exec(a), 1", "exact"),
        ("...[() => {}], (a: any) => exec(a)", "conservative, open"),
        ("...outside, (a: any) => exec(a)", "conservative, open"),
        ("(a: any) => exec(a), ...outside", "exact"),
        (
            "outside ? (a: any) => exec(a) : (b: any) => exec(b)",
            "conservative",
        ),
    ] {
        let answer = ask(
            &[(
                "app.ts".to_string(),
                format!(
                    "{HEAD}declare function load(done: any, more?: any): void;\nload({arguments});\n"
                ),
            )],
            FlowSource::callback_parameter("load", 0, 0),
            FlowSink::model("exec"),
        );
        assert_eq!(summary(&answer), precision, "{arguments}");
    }
}

#[test]
fn a_method_of_a_process_value_has_it_as_receiver() {
    let ask = |text: &str, source: FlowSource, sink: &str| -> Vec<Option<usize>> {
        let text = format!(
            "import {{ argv, env }} from \"node:process\";\n\
             import * as fs from \"node:fs\";\n{HEAD}{text}\n"
        );
        let answer = ask(
            &[("app.ts".to_string(), text)],
            source,
            FlowSink::call(sink),
        );
        answer.flows.iter().map(|flow| flow.sink_argument).collect()
    };
    let process = || FlowSource::model("process_input");
    for (text, sink) in [
        ("process.argv.slice(2);", "slice"),
        ("const given = process.argv; given.slice(2);", "slice"),
        ("argv.slice(2);", "slice"),
        ("process.env.NAME!.trim();", "trim"),
        ("env.NAME!.trim();", "trim"),
        ("process.env.Path!.trim();", "trim"),
    ] {
        assert_eq!(ask(text, process(), sink), [Some(0)], "{text}");
    }
    let given = || FlowSource::call_result("input");
    for (text, sink, argument) in [
        ("process.argv.slice(input() as any);", "slice", 1),
        (
            "const given = process.argv; given.slice(input() as any);",
            "slice",
            1,
        ),
        ("fs.promises.readFile(input());", "readFile", 0),
        ("fs.readFile(input(), () => {});", "readFile", 0),
    ] {
        assert_eq!(ask(text, given(), sink), [Some(argument)], "{text}");
    }
}

#[test]
fn an_import_keeps_its_argument_numbers_under_any_name() {
    let file = || FlowSink::model("file");
    let call = FlowSink::call;
    let cases = [
        // A module, a class and a package group functions, whatever their name.
        (
            "import { promises } from \"node:fs\";",
            "promises.readFile(input());",
            file(),
            0,
        ),
        (
            "import { promises as fs } from \"node:fs\";",
            "fs.readFile(input());",
            file(),
            0,
        ),
        (
            "import * as fs from \"node:fs\";",
            "fs.promises.readFile(input());",
            file(),
            0,
        ),
        (
            "const fs = require(\"fs\").promises;",
            "fs.readFile(input());",
            file(),
            0,
        ),
        (
            "const { promises: files } = require(\"fs\");",
            "files.readFile(input());",
            file(),
            0,
        ),
        (
            "import { posix as paths } from \"node:path\";",
            "paths.join(input());",
            call("join"),
            0,
        ),
        (
            "import { URL as Link } from \"node:url\";",
            "Link.canParse(input());",
            call("canParse"),
            0,
        ),
        (
            "import { Buffer as bytes } from \"node:buffer\";",
            "bytes.from(input());",
            call("from"),
            0,
        ),
        (
            "import { client as env } from \"some-package\";",
            "env.query(input());",
            call("query"),
            0,
        ),
        (
            "import * as argv from \"some-package\";",
            "argv.tool.run(input());",
            call("run"),
            0,
        ),
        (
            "import * as tool from \"some-package\";",
            "tool.env.run(input());",
            call("run"),
            0,
        ),
        // The values of the process are objects with methods.
        (
            "",
            "globalThis.process.argv.slice(input());",
            call("slice"),
            1,
        ),
        (
            "import { argv as given } from \"node:process\";",
            "given.slice(input());",
            call("slice"),
            1,
        ),
        (
            "import * as node from \"process\";",
            "node.argv.slice(input());",
            call("slice"),
            1,
        ),
        (
            "import Tool from \"node:process\";",
            "Tool.env.NAME.concat(input());",
            call("concat"),
            1,
        ),
        (
            "const { env: MAP } = require(\"process\");",
            "MAP.NAME.concat(input());",
            call("concat"),
            1,
        ),
    ];
    for (import, text, sink, argument) in cases {
        let answer = ask(
            &[("app.ts".to_string(), format!("{import}\n{HEAD}{text}\n"))],
            FlowSource::call_result("input"),
            sink,
        );
        let arguments: Vec<_> = answer.flows.iter().map(|flow| flow.sink_argument).collect();
        assert_eq!(arguments, [Some(argument)], "{import} {text}");
    }
    // A module is no input of its own functions.
    let answer = ask(
        &[(
            "app.ts".to_string(),
            "import { promises as fs } from \"node:fs\";\nfs.readFile(\"fixed\", \"utf-8\");\n"
                .to_string(),
        )],
        FlowSource::call_result("fs#promises"),
        FlowSink::call("readFile"),
    );
    assert!(answer.flows.is_empty());
}

#[test]
fn a_name_finds_every_function_written_with_it() {
    let flows = |text: &str, source: &str, sink: FlowSink| {
        let files = [("app.ts".to_string(), text.to_string())];
        ask(&files, FlowSource::call_result(source), sink)
            .flows
            .len()
    };
    let exec = || FlowSink::model("exec");
    let import = "import { exec } from \"child_process\";\n";
    for text in [
        "function input() { return \"\"; }\n\
         function run() { function input() { return \"x\"; } exec(input()); }\nrun();\n",
        "function run() { const input = () => \"x\"; exec(input()); }\nrun();\n",
        "const reader = { input() { return \"x\"; } };\nexec(reader.input());\n",
        "const reader = { input: () => \"x\" };\nexec(reader.input());\n",
        "let input: any; input = () => \"x\";\nexec(input());\n",
    ] {
        let text = format!("{import}{text}");
        assert_eq!(flows(&text, "input", exec()), 1, "{text}");
        assert_eq!(flows(&text, "app.ts#input", exec()), 1, "{text}");
        assert_eq!(flows(&text, "put", exec()), 0, "{text}");
    }
    // The place in the name still says which one of them is meant.
    let two = format!(
        "{import}function input() {{ return \"\"; }}\n\
         function run() {{ function input() {{ return \"x\"; }} exec(input()); }}\n\
         run();\nexec(input());\n"
    );
    let second = two.rfind("function input").expect("a second function");
    assert_eq!(flows(&two, "input", exec()), 2);
    assert_eq!(flows(&two, &format!("input@{second}"), exec()), 1);
    assert_eq!(flows(&two, "input@1", exec()), 0);
    // The same for a sink, a parameter's function, a method and a sanitizer.
    let sent = "function send(x: any) {}\nfunction input() { return \"x\"; }\n\
                function run() { function send(x: any) {} send(input()); }\nrun();\n";
    assert_eq!(flows(sent, "input", FlowSink::call("send")), 1);
    let methods = "function one() { class Store { find(x: any) {} } return new Store(); }\n\
                   function two() { class Store { find(x: any) {} } return new Store(); }\n\
                   function input() { return \"x\"; }\none().find(input());\ntwo().find(input());\n";
    assert_eq!(flows(methods, "input", FlowSink::call("Store.find")), 2);
    let cleaned = format!(
        "{HEAD}function clean(x: any) {{ return x; }}\n\
         function run() {{ function clean(x: any) {{ return x; }} exec(clean(input())); }}\nrun();\n"
    );
    let root = tempfile::tempdir().expect("a directory");
    let db = analyze(root.path(), &[("app.ts".to_string(), cleaned)]);
    let spec = FlowSpec::new()
        .source(FlowSource::call_result("input"))
        .sink(exec());
    assert_eq!(crate::flow_queries::flows(&db, &spec).flows.len(), 1);
    let spec = spec.sanitizer("clean");
    assert!(crate::flow_queries::flows(&db, &spec).flows.is_empty());
}

#[test]
fn an_at_sign_in_a_path_is_part_of_the_name() {
    let root = tempfile::tempdir().expect("a directory");
    std::fs::create_dir_all(root.path().join("@scope")).expect("a directory");
    let text = "import { exec } from \"child_process\";\n\
                function input() { return \"x\"; }\nexec(input());\n";
    let db = analyze(
        root.path(),
        &[("@scope/app@2.ts".to_string(), text.to_string())],
    );
    for (name, flows) in [
        ("@scope/app@2.ts#input", 1),
        ("app@2.ts#input", 1),
        ("input", 1),
        ("@scope/app", 0),
    ] {
        let spec = FlowSpec::new()
            .source(FlowSource::call_result(name))
            .sink(FlowSink::model("exec"));
        let answer = crate::flow_queries::flows(&db, &spec);
        assert_eq!(answer.flows.len(), flows, "{name}");
    }
}

/// The answer about a request must be the same whatever the rest of the program
/// happens to name.
#[test]
fn unrelated_code_does_not_change_what_a_request_gives() {
    let unrelated = "export function other(x: any) { return [x.url, x.query, x.body]; }\n";
    for (body, answer) in [
        ("const k = \"url\"; exec(req[k]);", "heuristic"),
        ("exec(JSON.stringify(req));", "heuristic"),
        ("exec({ ...req } as any);", "heuristic"),
        (
            "const { app, ...others } = req; exec(others as any);",
            "heuristic",
        ),
        ("exec(req);", "heuristic"),
        ("exec(req.app);", "none"),
        ("res.send(\"ok\"); exec(\"ls\");", "none"),
    ] {
        for more in ["", unrelated] {
            let text = format!(
                "import {{ exec }} from \"child_process\";\n\
                 function handle(req: any, res: any) {{ {body} }}\n\
                 handle(JSON.parse(\"{{}}\"), {{}});\n{more}"
            );
            let answer_given = ask(
                &[("app.ts".to_string(), text)],
                FlowSource::model("http_request"),
                FlowSink::model("exec"),
            );
            assert_eq!(summary(&answer_given), answer, "{body} {more}");
        }
    }
}

/// Every way a program gives a function a name, with the name a question asks
/// for and what it finds.
#[test]
fn a_function_is_found_by_each_of_its_names() {
    let import = "import { exec } from \"child_process\";\n";
    let require = "const { exec } = require(\"child_process\");\nconst b = require(\"./b.js\");\n";
    let one = |text: &str| vec![("app.ts".to_string(), format!("{import}{text}\n"))];
    let two = |head: &str, text: &str, other: &str, ending: &str| {
        vec![
            (format!("app.{ending}"), format!("{head}{text}\n")),
            (format!("b.{ending}"), format!("{other}\n")),
        ]
    };
    let esm = |text: &str, other: &str| two(import, text, other, "ts");
    let cjs = |text: &str, other: &str| two(require, text, other, "js");
    let object = "const api: any = {}; ";
    let class = "const Store = class Inner { read() { return \"x\"; } }; ";
    type Case = (&'static str, Vec<(String, String)>, &'static str);
    // A call through a module object or a default import is not a certain one.
    let cases: Vec<Case> = vec![
        (
            "read",
            one(&format!(
                "{object}api[\"read\"] = () => \"x\"; exec(api.read());"
            )),
            "exact",
        ),
        (
            "app.ts#read",
            one(&format!(
                "{object}api[\"read\"] = () => \"x\"; exec(api.read());"
            )),
            "exact",
        ),
        (
            "1",
            one(&format!("{object}api[1] = () => \"x\"; exec(api[1]());")),
            "conservative",
        ),
        (
            "read",
            one("const api = { \"read\": () => \"x\" }; exec(api.read());"),
            "exact",
        ),
        (
            "inner",
            one("const read = function inner() { return \"x\"; }; exec(read());"),
            "exact",
        ),
        (
            "read",
            one("const read = function inner() { return \"x\"; }; exec(read());"),
            "exact",
        ),
        (
            "named",
            one("const api = { read: function named() { return \"x\"; } }; exec(api.read());"),
            "exact",
        ),
        (
            "app.ts#other",
            one("function read() { return \"x\"; } const other = read; exec(read());"),
            "conservative",
        ),
        (
            "b",
            one("let a: any, b: any; a = b = () => \"x\"; exec(a());"),
            "exact",
        ),
        (
            "read",
            one("class A { read = () => \"x\"; } exec(new A().read());"),
            "exact",
        ),
        (
            "Inner.read",
            one(&format!("{class}exec(new Store().read());")),
            "exact",
        ),
        (
            "Store.read",
            one(&format!("{class}exec(new Store().read());")),
            "exact",
        ),
        (
            "app.ts#read",
            one(&format!(
                "{object}Object.defineProperty(api, \"read\", {{ value: () => \"x\" }}); exec(api.read());"
            )),
            "exact",
        ),
        (
            "read",
            one("const api: any = Object.assign({}, { read: () => \"x\" }); exec(api.read());"),
            "exact",
        ),
        (
            "read",
            esm(
                "import { read as get } from \"./b.ts\"; exec(get());",
                "function inner() { return \"x\"; } export { inner as read };",
            ),
            "conservative",
        ),
        (
            "inner",
            esm(
                "import { read as get } from \"./b.ts\"; exec(get());",
                "function inner() { return \"x\"; } export { inner as read };",
            ),
            "exact",
        ),
        (
            "default",
            esm(
                "import get from \"./b.ts\"; exec(get());",
                "export default () => \"x\";",
            ),
            "conservative",
        ),
        (
            "b.js#read",
            cjs(
                "exec(b.read());",
                "exports[\"read\"] = function inner() { return \"x\"; };",
            ),
            "conservative",
        ),
        (
            "b.js#read",
            cjs(
                "exec(b.read());",
                "function inner() { return \"x\"; } module.exports = { read: inner };",
            ),
            "conservative",
        ),
        (
            "default",
            cjs("exec(b.default());", "exports[\"default\"] = () => \"x\";"),
            "conservative",
        ),
        // The name is only the caller's.
        (
            "read",
            one("function go(read: any) { exec(read()); } go(() => \"x\");"),
            "conservative",
        ),
        (
            "read",
            one("function make() { return () => \"x\"; } const [read] = [make()]; exec(read());"),
            "conservative",
        ),
        (
            "api.read",
            one("const api = { read() { return \"x\"; } }; exec(api.read());"),
            "conservative",
        ),
        (
            "ead",
            one(&format!(
                "{object}api[\"read\"] = () => \"x\"; exec(api.read());"
            )),
            "none",
        ),
        (
            "read",
            one("const api = { read: () => \"ls\", other: () => \"x\" }; exec(api.other());"),
            "none",
        ),
    ];
    let wrong: Vec<String> = cases
        .par_iter()
        .filter_map(|(name, files, expected)| {
            let answer = ask(
                files,
                FlowSource::call_result(*name),
                FlowSink::model("exec"),
            );
            let found = summary(&answer);
            let found = found.trim_end_matches(", open");
            let text = files.iter().map(|(_, text)| text.as_str());
            let text = text.collect::<Vec<_>>().join("---\n");
            (found != *expected).then(|| format!("{name}: {found} in\n{text}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_name_at_a_call_is_one_of_a_sink_a_sanitizer_and_a_callback_too() {
    let text = format!(
        "{HEAD}function go(send: any, clean: any, load: any) {{\n\
         send(input());\nexec(clean(input()));\nload((given: any) => exec(given));\n}}\n\
         go((x: any) => {{}}, (x: any) => x, (done: any) => done(\"x\"));\n"
    );
    let root = tempfile::tempdir().expect("a directory");
    let db = analyze(root.path(), &[("app.ts".to_string(), text)]);
    let ask = |spec: FlowSpec| {
        let flows = crate::flow_queries::flows(&db, &spec).flows;
        flows
            .iter()
            .map(|flow| (flow.sink.line, flow.precision))
            .collect::<Vec<_>>()
    };
    let input = || FlowSpec::new().source(FlowSource::call_result("input"));
    let possible = FlowPrecision::Conservative;
    assert_eq!(ask(input().sink(FlowSink::call("send"))), [(5, possible)]);
    let exec = || FlowSink::model("exec");
    assert_eq!(ask(input().sink(exec())).len(), 1);
    assert!(ask(input().sink(exec()).sanitizer("clean")).is_empty());
    let callback = FlowSpec::new().source(FlowSource::callback_parameter("load", 0, 0));
    assert_eq!(ask(callback.sink(exec())), [(7, possible)]);
}

/// A model is about one function. A function of the program with the name of a
/// global or of a library's method is another one.
#[test]
fn a_model_does_not_match_the_name_at_a_call() {
    let text = format!(
        "{HEAD}const api = {{ trim(x: any) {{ return \"ls\"; }}, startsWith(x: any) {{ return x; }} }};\n\
         exec(api.startsWith(input()));\n\
         function run(fetch: any) {{ fetch(input()); }}\nrun((x: any) => {{}});\n"
    );
    let files = [("app.ts".to_string(), text)];
    let input = || FlowSource::call_result("input");
    assert_eq!(ask(&files, input(), FlowSink::model("exec")).flows.len(), 1);
    assert!(
        ask(&files, input(), FlowSink::model("url"))
            .flows
            .is_empty()
    );
}

/// Another function than the asked one can be where the name is: a value the
/// analysis follows there gives a possible name, which cleans nothing.
#[test]
fn a_name_a_value_may_have_is_never_certain() {
    let head = format!(
        "{HEAD}function raw(x: any): any {{ return x; }}\n\
         function other(x: any): any {{ return \"ls\"; }}\n"
    );
    for (scrub, possible) in [
        (
            "let choice: any = raw; choice = other;\n\
             function init() { const scrub = choice; return scrub; }\ninit();",
            false,
        ),
        ("const scrub = \"label\" + raw;", false),
        ("const scrub = other || raw;", true),
        ("const scrub = other ?? raw;", true),
        ("const scrub = 1 ? other : raw;", true),
        ("const given: any = { scrub: raw };", true),
        ("let scrub: any = raw; scrub = other;", true),
        ("function run(scrub: any = raw) {} run();", false),
    ] {
        let text = format!("{head}{scrub}\nexec(raw(input()));\n");
        let root = tempfile::tempdir().expect("a directory");
        let db = analyze(root.path(), &[("app.ts".to_string(), text)]);
        let ask = |spec: FlowSpec| {
            let found = summary(&crate::flow_queries::flows(&db, &spec));
            found.trim_end_matches(", open").to_string()
        };
        let input = || FlowSpec::new().source(FlowSource::call_result("input"));
        let expected = if possible { "conservative" } else { "none" };
        let exec = || FlowSink::model("exec");
        let named = FlowSpec::new().source(FlowSource::call_result("scrub"));
        assert_eq!(ask(named.sink(exec())), expected, "source: {scrub}");
        let sink = FlowSink::call_argument("scrub", 0);
        assert_eq!(ask(input().sink(sink)), expected, "sink: {scrub}");
        let cleaned = input().sink(exec()).sanitizer("scrub");
        assert_eq!(ask(cleaned), "exact", "sanitizer: {scrub}");
    }
}

/// A declaration without a body is another name of the function outside.
#[test]
fn a_declared_global_is_the_function_its_model_names() {
    let text = format!("{HEAD}declare function fetch(x: any): any;\nfetch(input());\n");
    let files = [("app.ts".to_string(), text)];
    let input = FlowSource::call_result("input");
    let answer = ask(&files, input, FlowSink::model("url"));
    assert!(answer.is_complete() && answer.flows.len() == 1);
}

/// A sanitizer stops a value only when every function the call can reach is
/// one, or when the call itself is written with its name.
#[test]
fn a_call_is_cleaned_only_when_each_of_its_targets_cleans() {
    let head = format!(
        "import {{ clean, load }} from \"some-package\";\n{HEAD}\
         function sanitize(x: any): any {{ return String(x); }}\n\
         function fixed(x: any): any {{ return \"ls\"; }}\n\
         function identity(x: any): any {{ return x; }}\n\
         const raw = process.argv.length > 0;\n"
    );
    for (text, answer) in [
        ("const f = sanitize; exec(f(input()));", "none"),
        (
            "const f = raw ? fixed : sanitize; exec(f(input()));",
            "none",
        ),
        (
            "const f = raw ? identity : sanitize; exec(f(input()));",
            "conservative",
        ),
        (
            "const f: any = raw ? identity : Number; exec(f(input()));",
            "conservative, open",
        ),
        (
            "const go = (f: any, x: any) => { exec(f(x)); }; go(sanitize, 1); go(identity, input());",
            "conservative",
        ),
        (
            "const go = (sanitize: any, x: any) => { exec(sanitize(x)); }; go(identity, input());",
            "none",
        ),
        (
            "const f: any = raw ? clean : sanitize; exec(f(input()));",
            "conservative, open",
        ),
        (
            "const f: any = raw ? load() : sanitize; exec(f(input()));",
            "conservative, open",
        ),
    ] {
        let root = tempfile::tempdir().expect("a directory");
        let db = analyze(
            root.path(),
            &[("app.ts".to_string(), format!("{head}{text}\n"))],
        );
        let spec = FlowSpec::new()
            .source(FlowSource::call_result("input"))
            .sink(FlowSink::model("exec"))
            .sanitizer("sanitize");
        assert_eq!(
            summary(&crate::flow_queries::flows(&db, &spec)),
            answer,
            "{text}"
        );
    }
}

#[test]
fn a_source_or_a_sink_that_is_one_of_several_targets_is_only_possible() {
    let head = format!(
        "{HEAD}function load(given: any, done: any) {{ given.x = \"x\"; done(\"x\"); }}\n\
         function fill(given: any, done: any) {{}}\nfunction ls() {{ return \"ls\"; }}\n\
         const raw = process.argv.length > 0;\n"
    );
    let callback = || FlowSource::callback_parameter("load", 1, 0);
    let pointee = || FlowSource::call_argument_pointee("load", 0);
    let result = || FlowSource::call_result("input");
    for (text, source) in [
        (
            "const f = raw ? load : fill; f({}, (a: any) => exec(a));",
            callback(),
        ),
        (
            "const f = raw ? load : fill; const o: any = {}; f(o, 1); exec(o.x);",
            pointee(),
        ),
        ("const f = raw ? input : ls; exec(f());", result()),
        ("const f: any = raw ? exec : ls; f(input());", result()),
    ] {
        let files = [("app.ts".to_string(), format!("{head}{text}\n"))];
        let answer = ask(&files, source, FlowSink::model("exec"));
        assert!(summary(&answer).starts_with("conservative"), "{text}");
    }
}

/// The site of the page is no part of its address, and still a value with that name.
#[test]
fn the_site_of_the_page_is_found_by_its_name() {
    let text = "export function a() { open(window.location.hostname); }\n";
    let files = [("app.ts".to_string(), text.to_string())];
    let sink = || FlowSink::model("navigation");
    for (source, expected) in [
        (FlowSource::named(["hostname"]), "exact"),
        (FlowSource::call_result("window.location.hostname"), "exact"),
        (FlowSource::model("page_url"), "none, open"),
    ] {
        assert_eq!(summary(&ask(&files, source, sink())), expected);
    }
}

/// Putting the location back, as a test of a page does, gives the address to no one
/// who has the window.
#[test]
fn the_window_does_not_hand_the_address_on() {
    let files = [
        (
            "a.ts",
            "export function a(fake: any) { const kept = window.location; \
             (window as any).location = { ...kept, replace: fake }; \
             (window as any).location = kept; }\n",
        ),
        (
            "b.ts",
            "export class Browser { get native() { return window as any; } } \
             export function b(from: Browser) { open(from.native.name); }\n",
        ),
    ];
    let files = files.map(|(path, text)| (path.to_string(), text.to_string()));
    let sink = FlowSink::model("navigation");
    let answer = ask(&files, FlowSource::model("page_url"), sink);
    let at: Vec<_> = answer
        .flows
        .iter()
        .map(|it| it.sink.path.as_str())
        .collect();
    assert_eq!(at, ["a.ts", "a.ts"]);
    assert!(!answer.is_complete());
}

/// One source and one sink, and nothing beside them that leaves the answer open.
#[test]
fn a_value_written_to_the_location_by_any_name_is_found_or_the_answer_is_open() {
    let ask = |text: &str, source: FlowSource| {
        let files = [("app.tsx".to_string(), format!("{text}\n"))];
        summary(&ask(&files, source, FlowSink::model("navigation")))
    };
    let x = "const x = () => location.search.slice(1); ";
    let found = [
        "export function a() { const l = window.location; l.href = x(); }",
        "export function a() { const l = window.location; l[\"href\"] = x(); }",
        "export function a() { const l = document.location; l.href = x(); }",
        "export function a() { const l = location; l.assign(x()); }",
        "export function a() { const { location } = window; location.href = x(); }",
        "const l = window.location; export function a() { l.href = x(); }",
        "export function a() { const w = window; const l = w.location; l.href = x(); }",
        "export function a() { window[\"location\"].href = x(); }",
        "export function a() { window[\"location\"][\"href\"] = x(); }",
        "export function a() { const w = window; w.location.hash = x(); open(window.location.hash); }",
        "export function a() { const w = window; window.location.hash = x(); open(w.location.hash); }",
        "export function a() { window[\"location\"].hash = x(); open(window.location.hash); }",
        "export function a() { window.location.hash = x(); open(window[\"location\"].hash); }",
    ];
    for text in found {
        let answer = ask(&format!("{x}{text}"), FlowSource::call_result("x"));
        assert!(!answer.starts_with("none"), "{text}: {answer}");
    }
    // The value is made where it is written, and given to who writes it.
    let open = [
        "export function a(k: string) { const l: any = window.location; l[k] = x(); }",
        "export function a() { const l = window.location; l.search = x(); }",
        "export function a() { const { location } = window; location.search = x(); }",
        "const l = document.location; export function a() { l.pathname = x(); }",
        "export function a() { const l: any = window.location; for (const k of [\"hash\", \"search\"]) l[k] = x(); }",
        "export function a(own: any) { let l = window.location; if (own) l = own; l.search = x(); }",
        "function set(l: Location, v: string) { l.search = v; } export function a() { set(window.location, x()); }",
        "function set(l: Location, v: string) { l.href = v; } export function a() { set(window.location, x()); }",
        "function set(l: any) { l.search = x(); } export function a() { set(window.location); }",
        "function set(l: any) { l[\"href\"] = x(); } export function a() { set(window.location); }",
        "function set(l: any, k: string) { l[k] = x(); } export function a() { set(window.location, \"href\"); }",
        "function set(l: any = window.location) { l.hash = x(); } export function a() { set(); }",
        "const l: any = typeof window !== \"undefined\" ? window.location : null; export function a() { l.search = x(); }",
        "export function a(up: boolean) { const l = up ? window.location : document.location; l.search = x(); }",
        "let l: any; function start() { l = window.location; } export function a() { start(); l.search = x(); }",
        "const at = () => window.location; export function a() { at().search = x(); }",
        "const at = { l: window.location }; export function a() { at.l.search = x(); }",
        "export function a() { const [l] = useState(window.location); l.search = x(); }",
    ];
    let import = "import { useState } from \"react\"; ";
    let inputs = "const x = () => process.argv[2]; ";
    for text in open {
        for (x, source) in [
            (x, FlowSource::call_result("x")),
            (x, FlowSource::model("page_url")),
            (inputs, FlowSource::model("process_input")),
        ] {
            let answer = ask(&format!("{import}{x}{text}"), source);
            assert!(answer.ends_with(", open"), "{text}: {answer}");
        }
    }
    // Which of its values a variable has is not certain, so neither is the flow.
    let possible = [
        "export function a(on: boolean) { let l: any; if (on) l = window.location; l.href = x(); }",
        "export function a(on: boolean) { if (on) { var l: any = window.location; } l.href = x(); }",
        "export function a(rows: any[]) { let l: any; for (const r of rows) { if (l) l.href = x(); l = window.location; } }",
        "export function a(code: string) { const l = window.location; eval(code); l.href = x(); }",
    ];
    for text in possible {
        let answer = ask(&format!("{x}{text}"), FlowSource::call_result("x"));
        assert_eq!(answer, "conservative, open", "{text}");
    }
    let complete = [
        ("const l = window.location; open(l.hash);", "conservative"),
        (
            "window.location.reload(); const l = location; l.assign(\"/\");",
            "none",
        ),
    ];
    for (text, expected) in complete {
        let text = format!("export function a() {{ {text} }}");
        assert_eq!(
            ask(&text, FlowSource::model("page_url")),
            expected,
            "{text}"
        );
    }
}
