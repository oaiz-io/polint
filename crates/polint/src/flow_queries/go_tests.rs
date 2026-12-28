use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use crate::analysis_kernel::{AnalysisKernel, KernelInput};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;
use crate::core::AnalysisDb;
use crate::sdk::dataflow::{
    FlowAnswer, FlowPrecision, FlowSink, FlowSource, FlowSpec, FlowUnknown,
};

/// Small Go programs with what happens when they run and what the analysis says:
/// `=== name | reached or not | answer`, then the source of a package with a
/// function `Run`. Each package ends with [`TAIL`].
const PROGRAMS: &str = include_str!("go_programs.txt");

/// The source, the sink, the function that cleans a value, and a condition that
/// each run decides anew.
const TAIL: &str = r#"
var (
	Choices int
	Reached bool
)

func Input() string { return "TAG" }

func Clean(string) string { return "clean" }

func Any() bool {
	chosen := Choices%2 == 1
	Choices /= 2
	return chosen
}

func Sink(s string) {
	for i := range s {
		if s[i:min(i+3, len(s))] == "TAG" {
			Reached = true
		}
	}
}
"#;

struct Program {
    name: &'static str,
    reached: bool,
    answer: &'static str,
    text: String,
}

fn programs() -> Vec<Program> {
    let mut programs: Vec<Program> = Vec::new();
    for line in PROGRAMS.lines() {
        if let Some(title) = line.strip_prefix("=== ") {
            let parts: Vec<_> = title.split(" | ").collect();
            let [name, reached, answer] = parts[..] else {
                panic!("a title is `name | reached or not | answer`: {title}");
            };
            programs.push(Program {
                name,
                reached: reached == "reached",
                answer,
                text: String::new(),
            });
            continue;
        }
        let text = &mut programs.last_mut().expect("a title comes first").text;
        text.push_str(line);
        text.push('\n');
    }
    programs
}

/// Writes the programs as the packages `p0`, `p1`, ... of one module.
fn write_module(root: &Path, programs: &[Program]) {
    write(root, "go.mod", "module example.com/app\n\ngo 1.23\n");
    for (at, program) in programs.iter().enumerate() {
        let text = format!("package p{at}\n{}{TAIL}", program.text);
        write(root, &format!("p{at}/p.go"), &text);
    }
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("make a folder");
    std::fs::write(path, text).expect("write a file");
}

fn analyze(root: &Path) -> AnalysisDb {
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

/// The answer for every program, by its position, or none where the Go frontend
/// does not run.
fn answers(programs: &[Program]) -> Option<BTreeMap<usize, FlowAnswer>> {
    let root = tempfile::tempdir().expect("a directory");
    write_module(root.path(), programs);
    let db = analyze(root.path());
    if !crate::go::semantic::process::typed_frontend_loaded_for_tests(&db) {
        eprintln!("skipping: the typed Go frontend loaded no package here");
        return None;
    }
    let spec = FlowSpec::new()
        .source(FlowSource::call_result("Input"))
        .sink(FlowSink::call("Sink"))
        .sanitizer("Clean");
    let whole = crate::flow_queries::flows(&db, &spec);
    let mut answers: BTreeMap<usize, FlowAnswer> = BTreeMap::new();
    for flow in whole.flows {
        let at = package(&flow.sink.function).expect("a sink is in a program");
        answers.entry(at).or_default().flows.push(flow);
    }
    for unknown in whole.unknowns {
        let function = match &unknown {
            FlowUnknown::LeavesProgram { function, .. }
            | FlowUnknown::UntrackedValue { function, .. }
            | FlowUnknown::UnresolvedCall { function, .. } => function,
            // A budget, a deadline or a cycle can hide an arrival in any program.
            _ => {
                let unknown = serde_json::to_string(&unknown).expect("an unknown is data");
                panic!("the search was cut short: {unknown}")
            }
        };
        let Some(at) = package(function) else {
            // The compiler's wrapper of a library method is one for all programs. What
            // is reported there speaks for none of them.
            assert!(is_wrapper(function), "{function} is in no program");
            continue;
        };
        answers.entry(at).or_default().unknowns.push(unknown);
    }
    Some(answers)
}

/// Whether the compiler made a function to wrap a method: for a method value
/// (`b.Write`), or for a method expression (`(*bytes.Buffer).Write`).
fn is_wrapper(function: &str) -> bool {
    function.ends_with("$bound") || function.ends_with("$thunk")
}

/// The position of the program a function's name is in.
fn package(function: &str) -> Option<usize> {
    let (_, rest) = function.split_once("example.com/app/p")?;
    rest.split(|digit: char| !digit.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The most certain flow, and `open` for an answer that is not complete.
fn summary(answer: &FlowAnswer) -> String {
    let flow = match answer.flows.iter().map(|flow| flow.precision).min() {
        None => "none",
        Some(FlowPrecision::Exact) => "exact",
        Some(FlowPrecision::SetupAware) => "setup-aware",
        Some(FlowPrecision::Conservative) => "conservative",
        Some(FlowPrecision::Heuristic) => "heuristic",
    };
    let open = if answer.is_complete() { "" } else { ", open" };
    format!("{flow}{open}")
}

/// Where an answer says that a value was lost.
fn places(answer: &FlowAnswer) -> String {
    let place = |unknown: &FlowUnknown| match unknown {
        FlowUnknown::LeavesProgram { line, callee, .. } => {
            let callee = callee.as_deref().unwrap_or("the caller");
            format!(", line {line} into {callee}")
        }
        FlowUnknown::UntrackedValue {
            line, construct, ..
        } => format!(", line {line}: {construct}"),
        _ => String::new(),
    };
    answer.unknowns.iter().map(place).collect()
}

/// Whether an answer is true of a program: a value that arrives is found or
/// reported, and one that does not is never certain.
fn holds(program: &Program, answer: &str) -> bool {
    if program.reached {
        answer != "none"
    } else {
        !answer.starts_with("exact") && !answer.starts_with("setup-aware")
    }
}

#[test]
fn every_go_program_gets_its_answer() {
    let programs = programs();
    let Some(answers) = answers(&programs) else {
        return;
    };
    let empty = FlowAnswer::default();
    let mut other = String::new();
    let mut wrong = BTreeSet::new();
    for (at, program) in programs.iter().enumerate() {
        let answer = answers.get(&at).unwrap_or(&empty);
        let got = summary(answer);
        if got != program.answer {
            other.push_str(&format!(
                "{}: expected {}, got {got}{}\n",
                program.name,
                program.answer,
                places(answer)
            ));
        }
        if !holds(program, &got) {
            wrong.insert(program.name);
        }
    }
    assert!(other.is_empty(), "{other}");
    assert!(
        wrong.is_empty(),
        "lost in silence or wrongly certain: {}",
        Vec::from_iter(wrong).join(", ")
    );
}

/// Runs every program with each way its conditions can go, and compares the
/// sinks a value reached with the table.
#[test]
fn every_go_program_does_what_the_table_says() {
    let programs = programs();
    let root = tempfile::tempdir().expect("a directory");
    write_module(root.path(), &programs);
    let packages = 0..programs.len();
    let imports: String = packages
        .clone()
        .map(|at| format!("import \"example.com/app/p{at}\"\n"))
        .collect();
    let runs: String = packages
        .map(|at| format!("\trun({at}, p{at}.Run, &p{at}.Choices, &p{at}.Reached)\n"))
        .collect();
    let main = format!(
        "package main\n\nimport (\n\t\"fmt\"\n\t\"log\"\n\t\"log/slog\"\n\t\"os\"\n)\n{imports}\n\
         // A program can change what belongs to the process.\n\
         var out, err, structured = os.Stdout, os.Stderr, slog.Default()\n\n\
         func reset() {{\n\
         \tos.Stdout, os.Stderr = out, err\n\
         \tslog.SetDefault(structured)\n\
         \tlog.SetOutput(err)\n\
         \tlog.SetPrefix(\"\")\n\
         \tlog.SetFlags(log.LstdFlags)\n\
         }}\n\n\
         func run(at int, run func(), choices *int, reached *bool) {{\n\
         \tfor way := range 16 {{\n\
         \t\t*choices = way\n\
         \t\tfunc() {{ defer reset(); defer func() {{ recover() }}(); run() }}()\n\
         \t}}\n\
         \tif *reached {{ fmt.Printf(\"\\nREACHED %d\\n\", at) }}\n\
         }}\n\n\
         func main() {{\n{runs}}}\n"
    );
    write(root.path(), "main/main.go", &main);
    let output = Command::new("go")
        .args(["run", "./main"])
        .current_dir(root.path())
        .env("GOFLAGS", "-mod=mod")
        .env("GOWORK", "off")
        .output();
    let Ok(output) = output else {
        eprintln!("skipping: there is no Go toolchain here");
        return;
    };
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    let reached: BTreeSet<usize> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("REACHED "))
        .map(|at| at.parse().expect("a position"))
        .collect();
    let other: Vec<&str> = programs
        .iter()
        .enumerate()
        .filter(|(at, program)| reached.contains(at) != program.reached)
        .map(|(_, program)| program.name)
        .collect();
    assert!(
        other.is_empty(),
        "the table is wrong about: {}",
        other.join(", ")
    );
}

/// Asks about the Go and the TypeScript sources of one repository at once.
#[cfg(feature = "lang-typescript")]
#[test]
fn a_scan_of_two_languages_answers_for_each_as_a_scan_of_it_alone() {
    let go = "package app\n\nimport (\n\t\"os\"\n\t\"strings\"\n)\n\n\
        type box struct{ v string }\n\n\
        func run() {\n\tb := &box{v: input()}\n\tsink(strings.TrimSpace(b.v))\n\
        \tos.Setenv(\"A\", b.v)\n\tsink(input())\n}\n\n\
        func input() string { return \"a\" }\n\nfunc sink(string) {}\n";
    let ts = "function input() { return process.argv[2]; }\nfunction sink(text: string) {}\n\
        export function run(o: any) {\n  const b = { v: input() };\n  sink(b.v.trim());\n\
        \u{20} o.keep(b.v);\n  sink(input());\n}\n";
    let module = ("go.mod", "module example.com/app\n\ngo 1.23\n");
    let answer = |files: &[(&str, &str)]| {
        let root = tempfile::tempdir().expect("a directory");
        for (path, text) in files {
            write(root.path(), path, text);
        }
        let db = analyze(root.path());
        let loaded = crate::go::semantic::process::typed_frontend_loaded_for_tests(&db);
        let spec = FlowSpec::new()
            .source(FlowSource::call_result("input"))
            .sink(FlowSink::call("sink"));
        let mut answer = crate::flow_queries::flows(&db, &spec);
        // A file's number depends on the scan.
        for flow in &mut answer.flows {
            let ends = [&mut flow.source, &mut flow.sink];
            for step in flow.steps.iter_mut().chain(ends) {
                step.file = None;
            }
        }
        (loaded, answer)
    };
    let (loaded, go_alone) = answer(&[module, ("app.go", go)]);
    if !loaded {
        eprintln!("skipping: the typed Go frontend loaded no package here");
        return;
    }
    let (_, ts_alone) = answer(&[("app.ts", ts)]);
    let (_, both) = answer(&[module, ("app.go", go), ("app.ts", ts)]);
    for alone in [&go_alone, &ts_alone] {
        assert_eq!(alone.flows.len(), 2);
        assert!(!alone.is_complete());
    }
    assert_eq!(both.flows, [go_alone.flows, ts_alone.flows].concat());
    assert_eq!(
        both.unknowns,
        [go_alone.unknowns, ts_alone.unknowns].concat()
    );
}

/// A log line ends in the log, unless the program sets where the log goes to something of
/// its own. One that does not gets no unknown for its log.
#[test]
fn a_log_is_followed_only_where_the_program_redirects_it() {
    let answer = |setup: &str| {
        let root = tempfile::tempdir().expect("a directory");
        write(root.path(), "go.mod", "module example.com/app\n\ngo 1.23\n");
        let text = format!(
            "package app\n\nimport (\n\t\"bytes\"\n\t\"io\"\n\t\"log\"\n\t\"log/slog\"\n\t\"os\"\n)\n\n\
             var _, _ = io.Discard, os.Stderr\n\n\
             func run() {{\n\tvar b bytes.Buffer\n\t{setup}\n\tx := input()\n\
             \tlog.Print(x)\n\tslog.Info(\"m\", \"k\", x)\n\tsink(b.String())\n}}\n\n\
             func input() string {{ return \"a\" }}\n\nfunc sink(string) {{}}\n"
        );
        write(root.path(), "app.go", &text);
        let db = analyze(root.path());
        let loaded = crate::go::semantic::process::typed_frontend_loaded_for_tests(&db);
        let spec = FlowSpec::new()
            .source(FlowSource::call_result("input"))
            .sink(FlowSink::call("sink"));
        loaded.then(|| summary(&crate::flow_queries::flows(&db, &spec)))
    };
    let Some(alone) = answer("log.SetFlags(0)") else {
        eprintln!("skipping: the typed Go frontend loaded no package here");
        return;
    };
    assert_eq!(alone, "none");
    assert_eq!(answer("log.SetOutput(os.Stderr)").as_deref(), Some("none"));
    assert_eq!(answer("log.SetOutput(&b)").as_deref(), Some("conservative"));
    let structured = "slog.SetDefault(slog.New(slog.NewTextHandler(&b, nil)))";
    assert_eq!(answer(structured).as_deref(), Some("conservative"));
}
