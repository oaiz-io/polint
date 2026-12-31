//! Flows through the code of packages the configuration names.

use std::path::Path;

use crate::analysis_kernel::{AnalysisKernel, KernelInput, KernelOutput, package_graphs};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::flow_queries::tests as app_tests;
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

impl Program {
    fn write(&self, root: &Path) {
        let files = self.files.iter();
        let files: Vec<_> = files
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        write(root, &files);
    }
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
                    (".polint.toml".to_string(), list("")),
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
        if path == "src/app.tsx"
            && let Some((_, name)) = line.split_once(" from ")
        {
            let named = &mut files[0].1;
            named.insert_str(named.len() - 2, &format!("{} ", name.replace(';', ",")));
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

/// The bodies of a package are copied for at most so many groups of calls. The others use
/// the common bodies, whole: their values can reach the functions of each other, which is
/// said, and never one of a group that has its own copies.
#[test]
fn calls_beyond_the_limit_of_copies_are_mixed_and_said() {
    let calls: String = (0..70)
        .map(|at| {
            let (read, save) = match at {
                0 => ("readA()", "saveA"),
                69 => ("readB()", "saveB"),
                _ => ("\"x\"", "String"),
            };
            format!("const box{at} = box((v) => {save}(v)); box{at}.send({read});\n")
        })
        .collect();
    let db = app(
        &format!("import {{ box }} from \"p\";\n{calls}"),
        "export function box(f) { return { send: (v) => f(v) }; }\n",
    );
    let found = |from, to| !ask(&db, from, to).flows.is_empty();
    assert!(found("a", "A") && found("b", "B"));
    assert!(!found("a", "B") && !found("b", "A"));
    let program = db.ts_flow_program().program();
    let bodies = program.functions.iter();
    let bodies = bodies.filter(|it| it.file.starts_with("node_modules/p/"));
    let (copies, common): (Vec<_>, Vec<_>) = bodies.partition(|it| it.copy_of.is_some());
    assert!(copies.len() <= 64 * common.len());
    assert_eq!(
        copies.len() % 2,
        0,
        "a group has a copy of both bodies or of none"
    );
    // The calls without copies are open, at the lines of the app.
    let app = program
        .functions
        .iter()
        .find(|it| it.name == "src/app.tsx#<module>");
    assert!(!app.expect("the app").unsure.open.is_empty());
    let certain = |answer: FlowAnswer| {
        let mut flows = answer.flows.into_iter();
        flows.any(|flow| flow.precision == FlowPrecision::Exact)
    };
    assert!(!certain(ask(&db, "a", "A")) && !certain(ask(&db, "b", "B")));
}

/// Which file is read first decides nothing.
#[test]
fn the_order_of_files_does_not_change_an_answer() {
    let part = |read: &str, save: &str| {
        format!(
            "import {{ {read}, {save} }} from \"./io\";
import {{ box }} from \"p\";
box((v) => {save}(v)).send({read}());\n"
        )
    };
    let config = list("\"p\"");
    for (first, last) in [("a", "z"), ("z", "a")] {
        let root = tempfile::tempdir().expect("a directory");
        write(
            root.path(),
            &[
                (".polint.toml", &config),
                ("src/io.d.ts", IO),
                (&format!("src/{first}.ts"), &part("readA", "saveA")),
                (&format!("src/{last}.ts"), &part("readB", "saveB")),
                (
                    "node_modules/p/index.js",
                    "export function box(f) { return { send: (v) => f(v) }; }\n",
                ),
            ],
        );
        let db = run(root.path(), FLOWS).db;
        for (from, to, flows) in [("a", "A", 1), ("a", "B", 0), ("b", "A", 0), ("b", "B", 1)] {
            assert_eq!(
                ask(&db, from, to).flows.len(),
                flows,
                "{first}: {from} to {to}"
            );
        }
    }
}

/// Where polint has a model of a package's function, its code is not entered.
#[test]
fn a_model_of_polint_is_used_instead_of_the_code() {
    let log = "export function useQuery(options) { console.log(options.other); return {}; }\n";
    for (package, flows) in [("@tanstack/react-query", 0), ("p", 1)] {
        let root = tempfile::tempdir().expect("a directory");
        let app = format!(
            "{HEAD}import {{ useQuery }} from \"{package}\";
export function Page() {{
  const found = useQuery({{ queryKey: [\"a\"], queryFn: () => readA(), other: readB() }});
  return <button onClick={{() => saveA(found.data)}}/>;
}}\n"
        );
        write(
            root.path(),
            &[
                (".polint.toml", &list(&format!("\"{package}\""))),
                ("src/io.d.ts", IO),
                ("src/app.tsx", &app),
                (&format!("node_modules/{package}/index.js"), log),
            ],
        );
        let db = run(root.path(), FLOWS).db;
        let spec = FlowSpec::new().source(FlowSource::call_result("readB"));
        let answer = crate::flow_queries::flows(&db, &spec.sink(FlowSink::call("console.log")));
        assert_eq!(answer.flows.len(), flows, "{package}");
        assert_eq!(ask(&db, "a", "A").flows.len(), 1 - flows, "{package}");
    }
}

fn ask(db: &crate::core::AnalysisDb, from: &str, to: &str) -> FlowAnswer {
    let spec = FlowSpec::new().source(FlowSource::call_result(format!(
        "read{}",
        from.to_uppercase()
    )));
    let spec = spec.sink(FlowSink::call(format!("save{to}")));
    crate::flow_queries::flows(db, &spec)
}

/// What is wrong with the programs, each checked on a thread of its own: some checks keep
/// state for their thread.
fn wrong(check: impl Fn(Program) -> Option<String> + Sync) -> String {
    std::thread::scope(|scope| {
        let mut checks = Vec::new();
        for program in programs() {
            let check = &check;
            checks.push(scope.spawn(move || check(program)));
        }
        let wrong = checks.into_iter();
        let wrong = wrong.filter_map(|it| it.join().expect("a checked program"));
        wrong.collect::<Vec<_>>().join("\n")
    })
}

/// Which sinks get a value of unknown origin does not depend on the source a question
/// names, so questions with the same sinks share that part of the work.
#[test]
fn questions_with_the_same_sinks_ask_once_where_unknown_values_go() {
    let program = "import { box } from \"p\";
const one = box((v) => saveA(v));
one.fire(readA());
box((v) => saveB(v)).fire(readB());\n";
    let package = "const all = [];
export function box(f) { all.push(f); return { fire(v) { for (const g of all) g(v); } }; }\n";
    let question = |source: &str, sink: &str| {
        let spec = FlowSpec::new().source(FlowSource::call_result(source));
        spec.sink(FlowSink::call(sink))
    };
    let questions = [
        question("readA", "saveA"),
        question("readB", "saveA"),
        question("readA", "saveB"),
        question("readB", "saveA").sanitizer("clean"),
        question("readB", "saveA").deeper_paths(),
    ];
    let answer = |db: &crate::core::AnalysisDb, question: &FlowSpec| {
        format!("{:?}", crate::flow_queries::flows(db, question))
    };
    // A question asked of a program of its own shares nothing.
    let alone = questions.iter();
    let alone: Vec<String> = alone.map(|it| answer(&app(program, package), it)).collect();
    let db = app(program, package);
    let answers = |db| -> Vec<String> { questions.iter().map(|it| answer(db, it)).collect() };
    assert_eq!(answers(&db), alone);
    assert_eq!(db.ts_flow_program().origins_asked(), 4);
    assert_eq!(answers(&db), alone);
    assert_eq!(db.ts_flow_program().origins_asked(), 4);
}

/// A value goes where it goes and nowhere else; an answer that misses a pair says so.
#[test]
fn a_value_goes_through_a_package_to_the_function_its_call_was_given() {
    let wrong = wrong(|program| {
        let root = tempfile::tempdir().expect("a directory");
        program.write(root.path());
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
    });
    assert!(wrong.is_empty(), "\n{wrong}");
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
    run_with(root, capabilities, &Cache::new("", false))
}

fn run_with(root: &Path, capabilities: &[&str], cache: &Cache) -> KernelOutput {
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
fn the_reason_a_named_package_is_not_read_is_right() {
    let app = "import { a } from \"a\"; a();";
    let entry = |entry: &str| {
        format!(r#"{{"name":"a","version":"1.0.0","type":"module","exports":"{entry}"}}"#)
    };
    let config = |exclude: &str| format!("[workspace]\nexclude = [{exclude}]\n{}", list("\"a\""));
    for (config, manifest, reason) in [
        (
            config("\"**/node_modules/**\""),
            entry("./gone.js"),
            "no file of it could be read",
        ),
        (
            config("\"**/node_modules/**\""),
            entry("./part.node"),
            "is not a file polint reads",
        ),
        (
            config("\"**/node_modules/a/**\""),
            entry("./index.js"),
            "an exclude pattern leaves it out",
        ),
    ] {
        let files = [
            (".polint.toml", config.as_str()),
            ("app.ts", app),
            ("node_modules/a/package.json", manifest.as_str()),
            ("node_modules/a/index.js", "export const a = () => 1;"),
            ("node_modules/a/part.node", "native"),
        ];
        let (_, said) = read(&files, FLOWS);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains(reason), "{reason}: {said:?}");
    }
    let config = list("\"a\"");
    let (_, said) = read(&[(".polint.toml", &config), ("app.ts", app)], FLOWS);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("it is not installed"), "{said:?}");
}

/// A link to a folder outside of the repository, and one to a folder of another name.
#[cfg(unix)]
#[test]
fn a_package_is_known_by_the_name_an_import_says() {
    let config = list("\"out\", \"other\"");
    let root = tempfile::tempdir().expect("a directory");
    let store = tempfile::tempdir().expect("a store");
    write(
        store.path(),
        &[("node_modules/out/index.js", "export const a = () => 1;")],
    );
    write(
        root.path(),
        &[
            (".polint.toml", &config),
            (
                "app.ts",
                "import { a } from \"out\"; import { b } from \"other\"; a(b);",
            ),
            ("node_modules/lib/index.js", "export const b = () => 1;"),
        ],
    );
    let link = |target: &Path, at: &str| {
        std::os::unix::fs::symlink(target, root.path().join(at)).expect("a link");
    };
    link(&store.path().join("node_modules/out"), "node_modules/out");
    link(Path::new("lib"), "node_modules/other");
    let (read, said) = read_at(root.path(), FLOWS);
    assert_eq!(read, ["app.ts", "node_modules/lib/index.js"]);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("`out`") && said[0].contains("outside of the repository"));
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

/// The check goes on without it: what it is given leaves the program, and the other
/// packages are followed. The files are not analysed as one program instead.
#[test]
fn a_package_over_the_budget_is_left_out_and_said() {
    let config = list("\"a\", \"dear\"");
    let files = [
        (".polint.toml", config.as_str()),
        ("src/io.d.ts", IO),
        (
            "src/app.tsx",
            "import { readA, readB, saveA, saveB } from \"./io\";
import { run } from \"a\"; import { dear } from \"dear\";
run((v) => saveA(v), readA()); dear((v) => saveB(v), readB());",
        ),
        (
            "node_modules/a/index.js",
            "export const run = (f, v) => { f(v); };",
        ),
        (
            "node_modules/dear/index.js",
            "import { part } from \"part\"; export const dear = (f, v) => part(f, v);",
        ),
        (
            "node_modules/part/index.js",
            "export const part = (f, v) => f(v);",
        ),
    ];
    let dear = "node_modules/dear";
    let part = "node_modules/part";
    for (over, left, names) in [
        (&[][..], 4, &[][..]),
        (&[dear][..], 2, &["`dear`"][..]),
        (&[part][..], 3, &["`part`"][..]),
        (&[dear, part][..], 2, &["`dear`", "`part`"][..]),
        // The app's own graph: the same files are analysed as one program.
        (&["."][..], 4, &[][..]),
        (&[".", dear][..], 2, &["`dear`"][..]),
    ] {
        let root = tempfile::tempdir().expect("a directory");
        write(root.path(), &files);
        let output = package_graphs::with_small_budget_for_test(over, || run(root.path(), FLOWS));
        let sources = output.db.files().iter();
        let sources = sources.filter(|file| !file.relative_path.ends_with(".d.ts"));
        assert_eq!(sources.count(), left, "{over:?}");
        let said = output.diagnostics.iter();
        let said: Vec<_> = said
            .filter(|it| it.message.contains("over the budget"))
            .collect();
        assert_eq!(said.len(), names.len(), "{over:?}: {said:?}");
        for (diagnostic, name) in said.iter().zip(names) {
            assert!(diagnostic.message.contains(name), "{}", diagnostic.message);
        }
        let followed = |from, to| !ask(&output.db, from, to).flows.is_empty();
        assert!(followed("a", "A"), "{over:?}");
        assert_eq!(followed("b", "B"), names.is_empty(), "{over:?}");
        assert!(names.is_empty() || !ask(&output.db, "b", "B").is_complete());
    }
}

/// Also with entries in the settings, no package that is not named comes in when the app's
/// own graph cannot be built.
#[test]
fn an_app_without_a_graph_of_its_own_keeps_to_the_list() {
    let config = format!("{}entries = [\"app.ts\"]\n", list("\"a\""));
    let root = tempfile::tempdir().expect("a directory");
    write(
        root.path(),
        &[
            (".polint.toml", &config),
            (
                "app.ts",
                "import { a } from \"a\"; import { b } from \"b\"; a(b);",
            ),
            ("node_modules/a/index.js", "export const a = (v) => v;"),
            ("node_modules/b/index.js", "export const b = 1;"),
        ],
    );
    let expected = (
        vec!["app.ts".to_string(), "node_modules/a/index.js".to_string()],
        Vec::<String>::new(),
    );
    assert_eq!(read_at(root.path(), FLOWS), expected);
    let retried =
        package_graphs::with_small_budget_for_test(&["."], || read_at(root.path(), FLOWS));
    assert_eq!(retried, expected);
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

/// Everything an answer says, for each pair and for all sources and sinks at once.
fn answers(db: &crate::core::AnalysisDb) -> String {
    let mut text = String::new();
    let mut say = |answer: FlowAnswer| {
        let mut flows: Vec<_> = answer
            .flows
            .iter()
            .map(|flow| format!("{flow:?}"))
            .collect();
        let mut unknowns: Vec<_> = answer.unknowns.iter().map(|it| format!("{it:?}")).collect();
        flows.sort();
        unknowns.sort();
        let complete = answer.is_complete();
        text += &format!(
            "{complete}\n{}\n{}\n",
            flows.join("\n"),
            unknowns.join("\n")
        );
    };
    for (from, to) in [("a", "A"), ("a", "B"), ("b", "A"), ("b", "B")] {
        say(ask(db, from, to));
    }
    let spec = FlowSpec::new()
        .source(FlowSource::call_result("readA"))
        .source(FlowSource::call_result("readB"))
        .source(FlowSource::named(["v", "value", "action"]))
        .sink(FlowSink::call("saveA"))
        .sink(FlowSink::call("saveB"))
        .sink(FlowSink::call("push"));
    say(crate::flow_queries::flows(db, &spec));
    text
}

/// The graphs of the packages, built now or read from the store, answer as the program
/// that has all their files.
#[test]
fn joined_graphs_of_packages_answer_every_question_as_the_whole_program() {
    let wrong = wrong(|program| {
        let root = tempfile::tempdir().expect("a directory");
        program.write(root.path());
        let cache = Cache::new(root.path().join("cache"), true);
        let whole =
            package_graphs::with_whole_program_for_test(|| answers(&run(root.path(), FLOWS).db));
        let _ = package_graphs::take_package_graph_run_stats_for_test();
        let built = answers(&run_with(root.path(), FLOWS, &cache).db);
        let first = package_graphs::take_package_graph_run_stats_for_test();
        let read = answers(&run_with(root.path(), FLOWS, &cache).db);
        let second = package_graphs::take_package_graph_run_stats_for_test();
        let mut wrong = Vec::new();
        if first.builds < 2 || first.fallbacks > 0 {
            wrong.push("the first run joined no graphs".to_string());
        }
        if second.builds > 0 || second.hits < 2 {
            wrong.push("the second run did not read the graphs".to_string());
        }
        for (name, answer) in [("built", built), ("read", read)] {
            let differs = whole
                .lines()
                .zip(answer.lines())
                .find(|(one, two)| one != two);
            if let Some((one, two)) = differs {
                wrong.push(format!("{name}\n  whole:  {one}\n  joined: {two}"));
            } else if whole != answer {
                wrong.push(format!("{name} has other rows"));
            }
        }
        (!wrong.is_empty()).then(|| format!("{}: {}", program.name, wrong.join("; ")))
    });
    assert!(wrong.is_empty(), "\n{wrong}");
}

/// Apps whose functions take different callbacks, some of which also go into a package:
/// `name | code`. The callbacks and helpers of the app are found with a named package as
/// without one.
const CALLBACKS_IN_THE_APP: &[(&str, &str)] = &[
    (
        "a fixed helper beside the callback",
        "function audit(v) { saveA(v); }
function submit(v, done) { audit(v); done(v); }
submit(readA(), (x) => saveB(x));
submit(\"clean\", (x) => x);",
    ),
    (
        "a closure that calls both",
        "function audit(v) { saveA(v); }
function submit(v, done) { return () => { audit(v); done(v); }; }
submit(readA(), (x) => saveB(x))();
submit(\"clean\", (x) => x)();",
    ),
    (
        "a callback that calls back",
        "function wrap(v, notify) { const get = () => v; notify(get); }
wrap(readA(), (get) => saveA(get()));
wrap(readB(), (get) => saveB(get()));",
    ),
    (
        "a closure kept in a variable of the module",
        "let pending;
function wrap(v, notify) { pending = () => v; notify(); }
wrap(\"clean\", () => {});
wrap(readA(), () => { String(1); });
saveA(pending());",
    ),
    (
        "a helper and a package that both get the callback",
        "function audit(v) { saveA(v); }
function submit(v, done) { audit(v); done(v); connect(done); }
submit(readA(), (x) => saveB(x));
submit(\"clean\", (x) => { String(x); });",
    ),
    (
        "a callback that calls back beside a package",
        "function wrap(v, notify) { const get = () => v; notify(get); connect((x) => notify(() => x)); }
wrap(readA(), (get) => saveA(get()));
wrap(readB(), (get) => saveB(get()));",
    ),
    (
        "a closure kept beside a package",
        "let pending;
function wrap(v, notify) { pending = () => v; notify(); connect(notify); }
wrap(\"clean\", () => {});
wrap(readA(), () => { String(1); });
saveA(pending());",
    ),
];

/// What a list must not take away: each flow with its tier, and whether the answer is
/// complete.
fn kept(answer: &FlowAnswer) -> (Vec<(String, FlowPrecision)>, bool) {
    let flows = answer.flows.iter();
    let place = |step: &crate::sdk::dataflow::FlowStep| {
        format!("{}:{}:{}", step.path, step.line, step.column)
    };
    let mut flows: Vec<_> = flows
        .map(|it| {
            (
                format!("{} > {}", place(&it.source), place(&it.sink)),
                it.precision,
            )
        })
        .collect();
    flows.sort();
    (flows, answer.is_complete())
}

const CONNECT: &str = "export function connect(f) { return { send(v) { f(v); } }; }\n";

/// The same app with and without a named package, with a file that uses it.
fn with_and_without(files: &[(String, String)]) -> [crate::core::AnalysisDb; 2] {
    ["[\"p\"]", "false"].map(|packages| {
        let root = tempfile::tempdir().expect("a directory");
        let config = format!("[languages.ts]\npackage_graphs = {packages}\n");
        let own = files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()));
        let mut all: Vec<_> = own.collect();
        all.extend([
            (".polint.toml", config.as_str()),
            (
                "zz/uses.ts",
                "import { connect } from \"p\";\nconnect((v: any) => v);\n",
            ),
            ("node_modules/p/index.js", CONNECT),
        ]);
        write(root.path(), &all);
        run(root.path(), FLOWS).db
    })
}

#[test]
fn a_named_package_takes_no_flow_from_the_app() {
    let mut wrong = Vec::new();
    for (name, code) in CALLBACKS_IN_THE_APP {
        let text = format!("{HEAD}import {{ connect }} from \"p\";\n{code}\n");
        let files = [
            ("src/io.d.ts".to_string(), IO.to_string()),
            ("src/app.tsx".to_string(), text),
        ];
        let [with, without] = with_and_without(&files);
        let mut any = false;
        for (from, to) in [("a", "A"), ("a", "B"), ("b", "A"), ("b", "B")] {
            let (found, complete) = kept(&ask(&with, from, to));
            let (expected, was_complete) = kept(&ask(&without, from, to));
            any |= !expected.is_empty();
            let lost = expected.iter().any(|(place, tier)| {
                !found
                    .iter()
                    .any(|(other, now)| other == place && now <= tier)
            });
            if lost || (was_complete && !complete) {
                wrong.push(format!(
                    "{name}: {from}>{to}: {expected:?} {was_complete} became {found:?} {complete} {:?}",
                    ask(&with, from, to).unknowns
                ));
            }
        }
        assert!(any, "{name}: nothing to lose");
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A named package and a file that uses it, to stand beside an app.
fn package_beside(named: bool) -> Vec<(String, String)> {
    let manifest = r#"{"name":"p","version":"1.0.0","type":"module","exports":"./index.js"}"#;
    [
        (".polint.toml", list(if named { "\"p\"" } else { "" })),
        (
            "zz/uses.ts",
            "import { connect } from \"p\";\nconnect((v: any) => v);\n".to_string(),
        ),
        ("node_modules/p/package.json", manifest.to_string()),
        ("node_modules/p/index.js", CONNECT.to_string()),
    ]
    .map(|(path, text)| (path.to_string(), text))
    .to_vec()
}

/// All programs of the flow tables get the answers written there, or where the files beside
/// them already change one, the answer without a list.
#[test]
fn a_named_package_changes_no_answer_about_a_program_that_does_not_use_it() {
    let wrong = app_tests::wrong_programs(&package_beside(true), |_| true);
    let differs = |name: &str| wrong.iter().any(|it| it.starts_with(&format!("{name}: ")));
    let without = app_tests::wrong_programs(&package_beside(false), differs);
    assert_eq!(wrong, without);
}

#[test]
fn a_named_package_changes_no_answer_about_a_page_that_does_not_use_it() {
    let wrong = app_tests::wrong_pages(&package_beside(true), |_| true);
    assert!(
        wrong.is_empty(),
        "{} differ\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Which file an import of the app itself leads to is not for the list to decide, and one
/// build of a package that has several is only one it may load.
#[test]
fn a_list_keeps_every_way_an_import_can_go() {
    let audit = "import { audit } from \"#audit\";\naudit(readA());";
    let own = "import { audit } from \"client/audit\";\naudit(readA());";
    let outside = "import { audit } from \"q\";\naudit((v) => saveA(v), readA());";
    let branches = r#"{"node":"./src/server.js","default":"./src/browser.js"}"#;
    let client =
        |maps: &str| format!(r#"{{"name":"client","version":"1.0.0","type":"module"{maps}}}"#);
    let side = |save: &str| {
        format!(
            "import {{ save{save} }} from \"./io\";\nexport function audit(v) {{ save{save}(v); }}\n"
        )
    };
    let q =
        r#"{"name":"q","type":"module","exports":{"node":"./server.js","default":"./browser.js"}}"#;
    let call = "export function audit(f, v) { f(v); }\n";
    for loader in ["", "loader = \"conservative\"\n", "loader = \"node\"\n"] {
        for (code, maps, package) in [
            (
                audit,
                format!(r##","imports":{{"#audit":{branches}}}"##),
                false,
            ),
            (
                own,
                format!(r#","exports":{{"./audit":{branches}}}"#),
                false,
            ),
            (outside, String::new(), true),
        ] {
            let answers = ["[\"p\", \"q\"]", "false"].map(|packages| {
                let root = tempfile::tempdir().expect("a directory");
                let config = format!("[languages.ts]\npackage_graphs = {packages}\n{loader}");
                let app =
                    format!("{HEAD}import {{ connect }} from \"p\";\nconnect((v) => v);\n{code}\n");
                write(
                    root.path(),
                    &[
                        (".polint.toml", &config),
                        ("package.json", &client(&maps)),
                        ("src/io.d.ts", IO),
                        ("src/app.js", &app),
                        ("src/server.js", &side("A")),
                        ("src/browser.js", &side("B")),
                        ("node_modules/p/index.js", CONNECT),
                        ("node_modules/q/package.json", q),
                        ("node_modules/q/server.js", call),
                        ("node_modules/q/browser.js", call),
                    ],
                );
                let db = run(root.path(), &["dataflow", "call_graph"]).db;
                let graph: Vec<_> = calls(&db)
                    .into_iter()
                    .filter(|it| it.contains("audit"))
                    .collect();
                (kept(&ask(&db, "a", "A")), kept(&ask(&db, "a", "B")), graph)
            });
            let [with, without] = answers;
            if package {
                assert_eq!(with.0.0.len(), 1, "the build that is read: {loader}");
                let open = loader.contains("node") || !with.0.1;
                assert!(open, "another build is possible: {loader}");
                let exact = with.0.0.iter().any(|flow| flow.1 == FlowPrecision::Exact);
                assert!(!exact, "{loader}");
                if !loader.contains("node") {
                    assert!(
                        !with.2.iter().any(|it| it.contains("Exact")),
                        "{:?}",
                        with.2
                    );
                }
            } else {
                assert_eq!(with, without, "{loader} {code}");
            }
        }
    }
}

/// Each call of the program with what it reaches and how sure that is.
fn calls(db: &crate::core::AnalysisDb) -> Vec<String> {
    let names = |id| {
        let function = db
            .functions()
            .iter()
            .find(|it| it.id == id)
            .expect("a function");
        format!("{}#{}", db.path_for(function.file), function.name)
    };
    let sites = db.call_sites();
    let mut rows: Vec<String> = db
        .refined_call_edges()
        .iter()
        .map(|edge| {
            let site = sites.iter().find(|it| it.id == edge.site).expect("a call");
            let to = edge
                .target_function
                .map(names)
                .or(edge.synthetic_target.clone());
            let tier = edge.precision.tier();
            let at = format!("{}:{}", db.path_for(site.file), site.span.start_byte);
            format!("{at} {to:?} {tier:?} {:?}", edge.status)
        })
        .collect();
    rows.sort();
    rows.dedup();
    rows
}

/// A file of a package that cannot be read leaves out the package; one of the app is an
/// error, as without a list.
#[cfg(unix)]
#[test]
fn a_package_with_a_file_that_cannot_be_read_is_left_out_and_said() {
    use std::os::unix::fs::PermissionsExt as _;
    let config = list("\"p\", \"q\"");
    let app = format!(
        "{HEAD}import {{ connect }} from \"p\"; import {{ connect as other }} from \"q\";
connect((v) => saveA(v)).send(readA()); other((v) => saveB(v)).send(readB());\n"
    );
    for (file, denied) in [
        ("node_modules/p/index.js", true),
        ("node_modules/p/hidden.js", true),
        ("node_modules/p/hidden.js", false),
        ("src/app.js", false),
    ] {
        let root = tempfile::tempdir().expect("a directory");
        write(
            root.path(),
            &[
                (".polint.toml", &config),
                ("src/io.d.ts", IO),
                ("src/app.js", &app),
                (
                    "node_modules/p/index.js",
                    "export { connect } from \"./hidden.js\";\n",
                ),
                ("node_modules/p/hidden.js", CONNECT),
                ("node_modules/q/index.js", CONNECT),
            ],
        );
        let path = root.path().join(file);
        if denied {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
                .expect("take the permission");
            // Who may read everything cannot be denied a file.
            if std::fs::read(&path).is_ok() {
                continue;
            }
        } else {
            let mut bytes = std::fs::read(&path).expect("the file");
            bytes.extend(b"// caf\xe9\n");
            std::fs::write(&path, bytes).expect("write the file");
        }
        let loaded = load_config(root.path()).expect("config");
        let output = AnalysisKernel::run(KernelInput {
            loaded: &loaded,
            cache: &Cache::new("", false),
            config_digest: "config",
            rule_digest: "rules",
            plan: &AnalysisPlan::from_capability_names_for_test(FLOWS),
            parallel: false,
        });
        if file.starts_with("src/") {
            assert!(output.is_err(), "the app's own file is an error");
            continue;
        }
        let output = output.expect("the check goes on");
        let said = output
            .diagnostics
            .iter()
            .filter(|it| it.message.contains("`p`"));
        let said: Vec<_> = said.map(|it| it.message.as_str()).collect();
        assert_eq!(said.len(), 1, "{file}: {said:?}");
        assert!(said[0].contains("could not be read"), "{said:?}");
        let lost = ask(&output.db, "a", "A");
        assert!(lost.flows.is_empty() && !lost.is_complete(), "{file}");
        assert_eq!(
            ask(&output.db, "b", "B").flows.len(),
            1,
            "the other package is followed"
        );
    }
}

/// A call polint has a model for answers the same whether or not the code of its package is
/// in the program: every row of the model that says what comes back.
#[test]
fn a_call_with_a_model_does_not_change_when_its_package_is_named() {
    let app = crate::ts::constraints::platform::embedded().and_then(|it| it.app.as_ref());
    let rows = app.expect("the model").callbacks.iter();
    let names = rows
        .filter(|row| row.value.is_some())
        .flat_map(|row| &row.names);
    let mut modules: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (module, name) in names.filter_map(|name| name.split_once('#')) {
        if !name.contains('.') {
            modules.entry(module).or_default().push(name);
        }
    }
    assert!(modules.contains_key("react") && modules.contains_key("@tanstack/react-query"));
    let arguments = [
        "() => readB(), [readA()]",
        "readA(), () => readB(), () => readB()",
        "{ queryKey: [\"x\", readA()], queryFn: () => readB(), meta: readA(), placeholderData: readA() }",
    ];
    let parts = ["", ".data", ".error", "[0]", "[1]"];
    let mut wrong = Vec::new();
    for (module, names) in modules {
        let code: String = names
            .iter()
            .map(|name| format!("export function {name}(...args) {{ return args; }}\n"))
            .collect();
        for name in names {
            let mut text = format!("{HEAD}import {{ {name} }} from \"{module}\";\n");
            for (at, arguments) in arguments.iter().enumerate() {
                text += &format!("export function Page{at}() {{\n");
                text += &format!("  const found: any = {name}({arguments});\n");
                for part in parts {
                    text += &format!("  saveA(found{part});\n");
                }
                text += "}\n";
            }
            let [with, without] =
                [format!("[\"{module}\"]"), "false".to_string()].map(|packages| {
                    let root = tempfile::tempdir().expect("a directory");
                    write(
                        root.path(),
                        &[
                            (
                                ".polint.toml",
                                &format!("[languages.ts]\npackage_graphs = {packages}\n"),
                            ),
                            ("src/io.d.ts", IO),
                            ("src/app.tsx", &text),
                            (&format!("node_modules/{module}/index.js"), &code),
                        ],
                    );
                    let db = run(root.path(), FLOWS).db;
                    ["a", "b"].map(|from| {
                        let answer = ask(&db, from, "A");
                        let unknowns = answer.unknowns.iter().map(|it| format!("{it:?}"));
                        (kept(&answer), unknowns.collect::<Vec<_>>())
                    })
                });
            for (from, (with, without)) in ["a", "b"].iter().zip(with.iter().zip(&without)) {
                if with != without {
                    wrong.push(format!(
                        "{module}#{name} {from}:\n  {without:?}\n  {with:?}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}
