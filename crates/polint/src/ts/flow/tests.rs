use std::path::Path;

use rayon::prelude::*;

use crate::analysis_kernel::{AnalysisKernel, KernelInput};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::core::AnalysisDb;
use crate::sdk::dataflow::{FlowAnswer, FlowPrecision, FlowSink, FlowSource, FlowSpec};

/// Small programs with what is true of them and what the analysis says:
/// `=== name | truth | answer`, then the program, or `--- path` before each of
/// its files. A program of one file starts with [`HEAD`].
const PROGRAMS: &str = include_str!("programs.txt");

const HEAD: &str = "import { exec } from \"child_process\";
export function input(): string { return process.argv[2]; }
declare const outside: any;
";

struct Program {
    name: &'static str,
    truth: &'static str,
    answer: &'static str,
    files: Vec<(String, String)>,
}

fn programs() -> Vec<Program> {
    let mut programs: Vec<Program> = Vec::new();
    for line in PROGRAMS.lines() {
        if let Some(title) = line.strip_prefix("=== ") {
            let [name, truth, answer] = title.split(" | ").collect::<Vec<_>>()[..] else {
                panic!("a title is `name | truth | answer`: {title}");
            };
            programs.push(Program {
                name,
                truth,
                answer,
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
            files.push(("app.ts".to_string(), HEAD.to_string()));
        }
        let (_, text) = files.last_mut().expect("a file");
        text.push_str(line);
        text.push('\n');
    }
    programs
}

fn analyze(root: &Path, files: &[(String, String)]) -> AnalysisDb {
    for (path, text) in files {
        std::fs::write(root.join(path), text).expect("write a file");
    }
    let loaded = load_config(root).expect("config");
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: "config",
        rule_digest: "rules",
        plan: &AnalysisPlan::from_capability_names_for_test(&["dataflow"]),
        parallel: false,
    })
    .expect("the kernel runs")
    .db
}

fn ask(files: &[(String, String)], source: FlowSource, sink: FlowSink) -> FlowAnswer {
    let root = tempfile::tempdir().expect("a directory");
    let db = analyze(root.path(), files);
    crate::flow_queries::flows(&db, &FlowSpec::new().source(source).sink(sink))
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
    let wrong: Vec<String> = programs()
        .par_iter()
        .filter_map(|program| {
            let source =
                if program.name.starts_with("request: ") || program.name.starts_with("origin: ") {
                    FlowSource::model("http_request")
                } else {
                    FlowSource::call_result("input")
                };
            let answer = ask(&program.files, source, FlowSink::model("exec"));
            let summary = summary(&answer);
            let honest = match program.truth {
                "flow" | "may flow" => summary != "none",
                "no flow" => answer.flows.is_empty(),
                truth => panic!("unknown truth `{truth}`"),
            };
            (summary != program.answer || !honest).then(|| {
                format!(
                    "{}: expected {}, got {summary}\n  flows {:?}\n  unknowns {:?}",
                    program.name, program.answer, answer.flows, answer.unknowns
                )
            })
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// How a program calls a function a model names, and the import it needs.
fn written(name: &str, at: usize) -> (String, String) {
    match name.split_once('#') {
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
        &[("app.ts".to_string(), text)],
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
    let models = super::load_flow_models(root.path()).models;
    let mut kinds: Vec<&str> = models.sinks.iter().map(|sink| sink.kind.as_str()).collect();
    kinds.dedup();
    assert_eq!(kinds, ["exec", "code", "file", "url", "log"]);
    for kind in kinds {
        let mut lines = Vec::new();
        for sink in models.sinks.iter().filter(|sink| sink.kind == kind) {
            let positions = if sink.arguments.is_empty() {
                vec![0, 1]
            } else {
                sink.arguments.clone()
            };
            for name in &sink.target.functions {
                for position in &positions {
                    let at = lines.len();
                    let (import, callee) = written(name, at);
                    let before = "\"x\", ".repeat(usize::from(*position));
                    lines.push(format!(
                        "{import} export function a{at}() {{ {callee}({before}input()); }}"
                    ));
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
    let models = super::load_flow_models(root.path()).models;
    let mut lines = Vec::new();
    let mut keeps = Vec::new();
    let mut add = |target: &crate::analysis_neutral::taint::models::Target, kept: bool| {
        for name in &target.functions {
            let at = lines.len();
            let (import, callee) = written(name, at);
            lines.push(format!(
                "{import} export function a{at}() {{ exec(String({callee}(input()))); }}"
            ));
            keeps.push(kept);
        }
        if target.receivers == ["?"] {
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
        add(&propagator.target, true);
    }
    for target in models.sanitizers.iter().chain(&models.opaque) {
        add(target, false);
    }
    let kept: Vec<usize> = (0..lines.len()).filter(|at| keeps[*at]).collect();
    assert_eq!(lines_with_a_flow(&lines, FlowSink::model("exec")), kept);
}

#[test]
fn every_built_in_source_is_recognised() {
    let root = tempfile::tempdir().expect("a directory");
    let models = super::load_flow_models(root.path()).models;
    let mut lines = vec![
        "import { exec } from \"child_process\"; import * as express from \"express\"; \
         import * as http from \"node:http\"; import * as process_ from \"node:process\";"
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
        for field in &source.fields {
            let ty = source
                .parameter_type
                .as_deref()
                .expect("fields have a type");
            add(&typed(ty), format!("q.{field}"));
        }
        for ty in &source.target.receivers {
            for method in &source.target.methods {
                add(&typed(ty), format!("q.{method}(\"x\")"));
            }
        }
        for name in &source.target.functions {
            add("", format!("{}.x", name.replace("process#", "process_.")));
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
