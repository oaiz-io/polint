use super::*;

/// A server that builds SQL from a request in three ways, and once binds it.
const SERVER: &str = r#"package app

import (
	"database/sql"
	"fmt"
	"net/http"
	"strconv"
	"strings"
)

type Server struct{ db *sql.DB }

var lastSort string

func (s *Server) Search(w http.ResponseWriter, r *http.Request) {
	var q strings.Builder
	q.WriteString("select * from items where name = '")
	q.WriteString(r.FormValue("name"))
	q.WriteString("'")
	s.db.Query(q.String())
}

func (s *Server) Sort(w http.ResponseWriter, r *http.Request) {
	lastSort = r.FormValue("sort")
	s.sorted()
}

func (s *Server) sorted() { s.db.Query("select * from items order by " + lastSort) }

func (s *Server) Filter(w http.ResponseWriter, r *http.Request) {
	s.db.Query(fmt.Sprintf("select * from items where kind = '%s'", r.FormValue("kind")))
}

func (s *Server) Get(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.Atoi(r.FormValue("id"))
	if err != nil {
		http.Error(w, "no id", http.StatusBadRequest)
		return
	}
	s.db.Query("select * from items where id = ?", id)
}
"#;

const RULE: &str = r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/request-to-sql", description = "Request data must not build SQL text", severity = "error")]
pub(crate) fn request_to_sql(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let spec = FlowSpec::new()
        .source(FlowSource::model("http_request"))
        .sink(FlowSink::model("sql"))
        .untracked(FlowValueKind::Context)
        .untracked(FlowValueKind::Boolean)
        .untracked(FlowValueKind::Number);
    let answer = flow.flows(&spec);
    for found in &answer.flows {
        if found.precision <= FlowPrecision::Conservative {
            ctx.report(found.diagnostic(ctx.rule_id(), found.sink.function.clone()));
        }
    }
    let open: Vec<String> = answer.unknowns.iter().filter_map(|unknown| match unknown {
        FlowUnknown::LeavesProgram { callee: Some(callee), .. } => Some(callee.clone()),
        _ => None,
    }).collect();
    ctx.report(Diagnostic::warning(ctx.rule_id(), "<workspace>", DiagnosticRange::point(1, 1),
        format!("complete: {} {}", answer.is_complete(), open.join(", "))));
    Ok(())
}
"#;

const MAIN: &str = "use std::process::ExitCode;\nmod rule;\n\
    fn main() -> ExitCode { polint::runner::run_cli(vec![rule::request_to_sql()]) }\n";

/// What the rule says about a server: the functions with a flow, and the summary.
fn check(files: &[(&str, &str)]) -> (Vec<String>, String) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_file(
        &root.join(".polint.toml"),
        "[workspace]\ninclude = [\"app/**\"]\n\n[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_file(
        &root.join("go.mod"),
        "module example.com/shop\n\ngo 1.22\n\nrequire example.com/audit v1.0.0\n\n\
         replace example.com/audit => ./stubs/audit\n",
    );
    write_file(
        &root.join("stubs/audit/go.mod"),
        "module example.com/audit\n\ngo 1.22\n",
    );
    write_file(
        &root.join("stubs/audit/audit.go"),
        "package audit\n\nvar all []string\n\nfunc Keep(s string) { all = append(all, s) }\n\n\
         type Box struct{ Text string }\n\n\
         func View(b *Box) *Box { return b }\n\n\
         func Copy(b *Box) *Box { c := *b; return &c }\n\n\
         func Check(s string) error { return nil }\n",
    );
    for (path, text) in files {
        write_file(&root.join(path), text);
    }
    write_phase41_rule_pack(root, MAIN, RULE);
    let json = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let (mut flows, mut summary) = (Vec::new(), String::new());
    for diagnostic in diagnostics_for_rule(&json, "local/request-to-sql") {
        let message = diagnostic["message"].as_str().unwrap().to_string();
        if diagnostic["severity"] == "error" {
            flows.push(message.replace("(*example.com/shop/app.Server).", ""));
        } else {
            summary = message;
        }
    }
    flows.sort();
    (flows, summary)
}

#[test]
fn every_query_built_from_a_request_is_found_and_the_answer_is_complete() {
    let (flows, summary) = check(&[("app/server.go", SERVER)]);
    assert_eq!(flows, ["Filter", "Search", "sorted"]);
    assert_eq!(summary, "complete: true ");
}

#[test]
fn a_value_given_to_a_library_without_a_model_leaves_the_question_open() {
    let audited = "package app\n\nimport (\n\t\"net/http\"\n\n\t\"example.com/audit\"\n)\n\n\
        func (s *Server) Log(w http.ResponseWriter, r *http.Request) {\n\
        \taudit.Keep(r.FormValue(\"name\"))\n}\n";
    let (flows, summary) = check(&[("app/server.go", SERVER), ("app/log.go", audited)]);
    assert_eq!(flows, ["Filter", "Search", "sorted"]);
    assert_eq!(summary, "complete: false example.com/audit.Keep");
}

/// What a repository says of a library: a result shares memory unless it is a copy, and
/// an error quotes what went in although nothing else comes back.
#[test]
fn a_table_says_what_a_library_function_does_with_a_value() {
    let models = "[[go_flow_propagator]]\nfunction = \"example.com/audit.View\"\n\
        from = 0\nto = \"result\"\n\n\
        [[go_flow_propagator]]\nfunction = \"example.com/audit.Copy\"\n\
        from = 0\nto = \"result\"\nfresh = true\n\n\
        [[go_flow_opaque]]\nfunction = \"example.com/audit.Check\"\n";
    let handlers = "package app\n\nimport (\n\t\"net/http\"\n\n\t\"example.com/audit\"\n)\n\n\
        func (s *Server) Viewed(w http.ResponseWriter, r *http.Request) {\n\
        \tbox := &audit.Box{}\n\
        \taudit.View(box).Text = r.FormValue(\"name\")\n\
        \ts.db.Query(box.Text)\n}\n\n\
        func (s *Server) Copied(w http.ResponseWriter, r *http.Request) {\n\
        \tbox := &audit.Box{}\n\
        \taudit.Copy(box).Text = r.FormValue(\"name\")\n\
        \ts.db.Query(box.Text)\n}\n\n\
        func (s *Server) Checked(w http.ResponseWriter, r *http.Request) {\n\
        \tif err := audit.Check(r.FormValue(\"name\")); err != nil {\n\
        \t\ts.db.Query(err.Error())\n\t}\n}\n";
    let (flows, summary) = check(&[
        ("app/server.go", SERVER),
        ("app/box.go", handlers),
        (".polint/models/audit.toml", models),
    ]);
    assert_eq!(flows, ["Checked", "Filter", "Search", "Viewed", "sorted"]);
    assert_eq!(summary, "complete: true ");
}
