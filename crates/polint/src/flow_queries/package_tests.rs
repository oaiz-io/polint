//! Flows through the code of packages the configuration names.

use std::path::Path;

use crate::analysis_kernel::{AnalysisKernel, KernelInput, KernelOutput};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::sdk::dataflow::{FlowAnswer, FlowPrecision, FlowSink, FlowSource, FlowSpec};

/// Small apps with the packages they use: `=== name | truth | answer`, then the app, and
/// `--- p` before the code of each package. A pair `a>A` says that what `readA` gives
/// reaches `saveA`. No answer is complete, since a package can be given a function by
/// code that is not shown.
const PROGRAMS: &str = include_str!("package_programs.txt");

const HEAD: &str = "import { readA, readB, saveA, saveB } from \"./io\";\n";

const IO: &str = "export declare function readA(): string;
export declare function readB(): string;
export declare function saveA(value: any): void;
export declare function saveB(value: any): void;
";

struct Program {
    name: &'static str,
    truth: Vec<&'static str>,
    answer: Vec<&'static str>,
    files: Vec<(String, String)>,
}

fn programs() -> Vec<Program> {
    let mut programs: Vec<Program> = Vec::new();
    for line in PROGRAMS.lines() {
        if let Some(title) = line.strip_prefix("=== ") {
            let parts: Vec<_> = title.split(" | ").collect();
            let [name, truth, answer] = parts[..] else {
                panic!("a title is `name | truth | answer`: {title}");
            };
            let pairs = |text: &'static str| text.split(' ').filter(|it| *it != "-").collect();
            programs.push(Program {
                name,
                truth: pairs(truth),
                answer: pairs(answer),
                files: vec![
                    (".polint.toml".to_string(), list("\"p\"")),
                    ("src/io.d.ts".to_string(), IO.to_string()),
                    ("src/app.tsx".to_string(), HEAD.to_string()),
                ],
            });
            continue;
        }
        let files = &mut programs.last_mut().expect("a title comes first").files;
        if let Some(package) = line.strip_prefix("--- ") {
            files.push((format!("node_modules/{package}/index.js"), String::new()));
            continue;
        }
        let (path, text) = files.last_mut().expect("a file");
        text.push_str(line);
        text.push('\n');
        // The packages the app itself imports are the named ones.
        if path == "src/app.tsx" && line.ends_with(" from \"q\";") {
            files[0].1 = list("\"p\", \"q\"");
        }
    }
    programs
}

/// An app of one file with a package `p`.
fn app(app: &str, package: &str) -> crate::core::AnalysisDb {
    let root = tempfile::tempdir().expect("a directory");
    let app = format!("{HEAD}{app}");
    let config = list("\"p\"");
    write(
        root.path(),
        &[
            (".polint.toml", &config),
            ("src/io.d.ts", IO),
            ("src/app.tsx", &app),
            ("node_modules/p/index.js", package),
        ],
    );
    run(root.path(), FLOWS).db
}

/// The value reaches the same line of the package for each call, once.
#[test]
fn a_sink_in_a_package_is_one_flow_however_many_calls_reach_it() {
    let db = app(
        "import { put } from \"p\";
put(readA(), (v) => saveA(v));
put(readA(), (v) => saveB(v));\n",
        "export function put(v, f) { console.log(v); f(1); }\n",
    );
    let spec = FlowSpec::new().source(FlowSource::call_result("readA"));
    let answer = crate::flow_queries::flows(&db, &spec.sink(FlowSink::call("console.log")));
    let sinks: Vec<_> = answer.flows.iter().map(|flow| &flow.sink).collect();
    assert_eq!(sinks.len(), 1, "{sinks:?}");
    assert_eq!(sinks[0].path, "node_modules/p/index.js");
    assert_eq!(sinks[0].function, "node_modules/p/index.js#put");
}

fn ask(db: &crate::core::AnalysisDb, from: &str, to: &str) -> FlowAnswer {
    let spec = FlowSpec::new().source(FlowSource::call_result(format!(
        "read{}",
        from.to_uppercase()
    )));
    let spec = spec.sink(FlowSink::call(format!("save{to}")));
    crate::flow_queries::flows(db, &spec)
}

/// A value goes where it goes and nowhere else; an answer that misses a pair says so.
#[test]
fn a_value_goes_through_a_package_to_the_function_its_call_was_given() {
    let wrong = std::thread::scope(|scope| {
        let programs = programs();
        let check = |program: Program| {
            let root = tempfile::tempdir().expect("a directory");
            let files = program.files.iter();
            let files: Vec<_> = files
                .map(|(path, text)| (path.as_str(), text.as_str()))
                .collect();
            write(root.path(), &files);
            let db = run(root.path(), FLOWS).db;
            let mut wrong = Vec::new();
            for pair in ["a>A", "a>B", "b>A", "b>B"] {
                let (from, to) = pair.split_once('>').expect("a pair");
                let answer = ask(&db, from, to);
                let found = !answer.flows.is_empty();
                let certain = answer
                    .flows
                    .iter()
                    .any(|flow| flow.precision == FlowPrecision::Exact);
                if found != program.answer.contains(&pair)
                    || (found && !program.truth.contains(&pair))
                    || (certain && program.truth.len() > 1)
                    || (answer.is_complete() && program.truth.contains(&pair) && !found)
                {
                    let complete = answer.is_complete();
                    wrong.push(format!(
                        "{pair} found {found}, certain {certain}, complete {complete}"
                    ));
                }
            }
            (!wrong.is_empty()).then(|| format!("{}: {}", program.name, wrong.join("; ")))
        };
        let checks: Vec<_> = programs
            .into_iter()
            .map(|it| scope.spawn(move || check(it)))
            .collect();
        let checks = checks.into_iter().map(|it| it.join().expect("a program"));
        checks.flatten().collect::<Vec<_>>()
    });
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Writes the files, with a manifest for each installed package that has none.
fn write(root: &Path, files: &[(&str, &str)]) {
    let put = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("make a folder");
        std::fs::write(path, text).expect("write a file");
    };
    for (path, text) in files {
        put(path, text);
    }
    for (path, _) in files {
        let install = crate::analysis_neutral::package_graph::install_of(path).0;
        let manifest = format!("{install}/package.json");
        if install != "." && !root.join(&manifest).exists() {
            let name = install.rsplit("node_modules/").next().expect("a name");
            put(
                &manifest,
                &format!(
                    r#"{{"name":"{name}","version":"1.0.0","type":"module","exports":{{".":"./index.js","./*":"./*.js"}}}}"#
                ),
            );
        }
    }
}

fn run(root: &Path, capabilities: &[&str]) -> KernelOutput {
    let loaded = load_config(root).expect("config");
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: "config",
        rule_digest: "rules",
        plan: &AnalysisPlan::from_capability_names_for_test(capabilities),
        parallel: false,
    })
    .expect("the kernel runs")
}

/// The analysed files, and what is said about packages that were not.
fn read(files: &[(&str, &str)], capabilities: &[&str]) -> (Vec<String>, Vec<String>) {
    let root = tempfile::tempdir().expect("a directory");
    write(root.path(), files);
    read_at(root.path(), capabilities)
}

fn read_at(root: &Path, capabilities: &[&str]) -> (Vec<String>, Vec<String>) {
    let output = run(root, capabilities);
    let files = output.db.files().iter();
    let mut files: Vec<_> = files.map(|file| file.relative_path.to_string()).collect();
    files.sort();
    let said = output.diagnostics.iter();
    let said = said.filter(|it| it.message.contains("package_graphs"));
    (files, said.map(|it| it.message.clone()).collect())
}

fn list(names: &str) -> String {
    format!("[languages.ts]\npackage_graphs = [{names}]\n")
}

const FLOWS: &[&str] = &["dataflow"];

#[test]
fn a_named_package_is_read_with_what_it_needs_and_no_other() {
    let config = list("\"@kit/a\"");
    let files = [
        (".polint.toml", config.as_str()),
        // The import of what the named package needs stands first.
        (
            "src/a.ts",
            "import { b } from \"b\"; import { a } from \"@kit/a/sub\"; a(b);",
        ),
        ("src/z.ts", "import { c } from \"c\"; c();"),
        (
            "node_modules/@kit/a/sub.js",
            "export { b as a } from \"b\";",
        ),
        ("node_modules/@kit/a/index.js", "export const unused = 1;"),
        ("node_modules/b/index.js", "export const b = () => 1;"),
        ("node_modules/c/index.js", "export const c = () => 1;"),
    ];
    let expected = [
        "node_modules/@kit/a/sub.js",
        "node_modules/b/index.js",
        "src/a.ts",
        "src/z.ts",
    ];
    for capabilities in [FLOWS, &["call_graph"], &["dataflow", "call_graph"]] {
        let (read, said) = read(&files, capabilities);
        assert_eq!(read, expected);
        assert_eq!(said, [""; 0]);
    }
    // No rule that reads calls or flows: only the app.
    assert_eq!(read(&files, &["imports"]).0, ["src/a.ts", "src/z.ts"]);
}

#[test]
fn a_package_polint_has_a_model_of_is_read_only_by_name() {
    let app = "import { useState } from \"react\"; import { a } from \"a\"; a(useState);";
    let package = "import { useState } from \"react\"; export const a = () => useState(1);";
    for (names, react) in [("\"a\"", false), ("\"a\", \"react\"", true)] {
        let config = list(names);
        let files = [
            (".polint.toml", config.as_str()),
            ("app.ts", app),
            ("node_modules/a/index.js", package),
            (
                "node_modules/react/index.js",
                "export const useState = (v) => [v];",
            ),
        ];
        let (read, _) = read(&files, FLOWS);
        let found = read.contains(&"node_modules/react/index.js".to_string());
        assert_eq!(found, react, "{names}");
    }
}

#[test]
fn an_exclude_leaves_out_a_named_package_only_if_it_says_node_modules() {
    let app = "import { a } from \"a\"; a();";
    let manifest = r#"{"name":"a","type":"module","exports":"./dist/index.js"}"#;
    for (exclude, expected) in [
        ("\"**/dist/**\", \"**/node_modules/**\"", true),
        ("\"**/node_modules/a/**\"", false),
    ] {
        let config = format!("[workspace]\nexclude = [{exclude}]\n{}", list("\"a\""));
        let files = [
            (".polint.toml", config.as_str()),
            ("app.ts", app),
            ("dist/old.ts", "export const old = 1;"),
            ("node_modules/a/package.json", manifest),
            ("node_modules/a/dist/index.js", "export const a = () => 1;"),
        ];
        let (read, said) = read(&files, FLOWS);
        let found = read.contains(&"node_modules/a/dist/index.js".to_string());
        assert_eq!((found, said.is_empty()), (expected, expected), "{exclude}");
        assert!(!read.contains(&"dist/old.ts".to_string()) || !exclude.contains("dist"));
    }
}

/// Also without a loader in the settings, and from a file whose format is not known.
#[test]
fn one_build_of_a_named_package_is_read() {
    let manifest = r#"{"name":"a","exports":{"source":"./src.ts","import":"./index.js","require":"./index.cjs"}}"#;
    let app = r#"{"name":"app","type":"module"}"#;
    for loader in ["", "loader = \"without_node\"\n", "loader = \"node\"\n"] {
        let config = format!("{}{loader}", list("\"a\""));
        for extension in ["ts", "tsx", "jsx"] {
            let file = format!("app.{extension}");
            let files = [
                (".polint.toml", config.as_str()),
                ("package.json", app),
                (file.as_str(), "import { a } from \"a\"; a();"),
                ("node_modules/a/package.json", manifest),
                ("node_modules/a/src.ts", "export const a = () => 1;"),
                ("node_modules/a/index.js", "export const a = () => 1;"),
                ("node_modules/a/index.cjs", "exports.a = () => 1;"),
            ];
            let (read, _) = read(&files, FLOWS);
            assert_eq!(read, [file.as_str(), "node_modules/a/index.js"], "{loader}");
        }
    }
}

#[test]
fn a_named_package_that_is_not_read_is_said() {
    let config = list("\"gone\", \"unused\", \"a\"");
    let files = [
        (".polint.toml", config.as_str()),
        (
            "app.ts",
            "import { a } from \"a\"; import { b } from \"gone/sub\"; a(b);",
        ),
        ("node_modules/a/index.js", "export const a = () => 1;"),
        ("node_modules/unused/index.js", "export const u = () => 1;"),
    ];
    let (_, said) = read(&files, FLOWS);
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains("`gone`") && said[0].contains("`app.ts` imports it"));
    assert!(said[1].contains("`unused`") && said[1].contains("no analyzed file imports it"));
}

/// Links into one store, as pnpm makes them, and a link to a package of the workspace.
#[cfg(unix)]
#[test]
fn a_linked_package_is_read_once_with_what_it_needs() {
    let root = tempfile::tempdir().expect("a directory");
    let store = "node_modules/.pnpm";
    let config = list("\"a\", \"ui\"");
    let a = format!("{store}/a@1/node_modules/a/index.js");
    let b = format!("{store}/b@1/node_modules/b/index.js");
    let manifest = r#"{"name":"ui","type":"module","exports":"./index.js"}"#;
    write(
        root.path(),
        &[
            (".polint.toml", &config),
            (
                "app.ts",
                "import { a } from \"a\"; import { b } from \"b\"; import { ui } from \"ui\"; a(b, ui);",
            ),
            (&a, "export { b as a } from \"b\";"),
            (&b, "export const b = () => 1;"),
            ("packages/ui/package.json", manifest),
            ("packages/ui/index.js", "export const ui = () => 1;"),
        ],
    );
    let link = |target: &str, at: &str| {
        std::os::unix::fs::symlink(target, root.path().join(at)).expect("a link");
    };
    link(
        "../../b@1/node_modules/b",
        &format!("{store}/a@1/node_modules/b"),
    );
    link(".pnpm/a@1/node_modules/a", "node_modules/a");
    link(".pnpm/b@1/node_modules/b", "node_modules/b");
    link("../packages/ui", "node_modules/ui");
    let (read, said) = read_at(root.path(), FLOWS);
    let expected = [
        "app.ts",
        &a,
        &b,
        "node_modules/ui/index.js",
        "packages/ui/index.js",
    ];
    assert_eq!(read, expected);
    assert_eq!(said, [""; 0]);
}
