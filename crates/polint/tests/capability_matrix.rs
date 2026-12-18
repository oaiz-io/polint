//! Capability matrix: one assertion per (prelude fact view × language).
//!
//! Pins that each supported SDK fact view still returns non-empty, well-formed
//! data for languages that claim support, and that a thin-SDK rule pack reads
//! every fact view exactly as a pack linked against the embedded engine does.
//! Distinct from the golden corpus.

#![cfg(feature = "engine")]

use assert_cmd::Command;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|err| panic!("create parent dir for {}: {err}", path.display()));
    }
    let contents = unique_rule_pack_manifest_contents(path, contents);
    fs::write(path, contents.as_ref())
        .unwrap_or_else(|err| panic!("write fixture file {}: {err}", path.display()));
}

fn uniquify_rule_pack_manifest(path: &Path) {
    let contents = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("read fixture manifest {}: {err}", path.display()));
    let rewritten = unique_rule_pack_manifest_contents(path, &contents);
    fs::write(path, rewritten.as_ref())
        .unwrap_or_else(|err| panic!("rewrite fixture manifest {}: {err}", path.display()));
}

fn unique_rule_pack_manifest_contents<'a>(path: &Path, contents: &'a str) -> Cow<'a, str> {
    if !path
        .to_string_lossy()
        .replace('\\', "/")
        .ends_with("/.polint/rules/Cargo.toml")
    {
        return Cow::Borrowed(contents);
    }

    let suffix = rule_pack_suffix(path);
    let mut changed = false;
    let rewritten = contents
        .lines()
        .map(|line| {
            for prefix in [r#"name = "polint-local-rules"#, r#"name = "polint-rules"#] {
                if let Some(rest) = line.strip_prefix(prefix)
                    && let Some(rest) = rest.strip_prefix('"')
                {
                    changed = true;
                    return format!("{prefix}-{suffix}\"{rest}");
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");

    if changed {
        Cow::Owned(format!("{rewritten}\n"))
    } else {
        Cow::Borrowed(contents)
    }
}

/// The suffix that names the rule pack at `path` in the shared rules target
/// directory.
///
/// It is the same for the same test, test binary, and fixture layout on every
/// run, so a re-run rebuilds that test's rule host in place rather than adding
/// another one per temporary directory; tests that run at the same time get
/// different names, so they never build over each other's host. A path outside
/// a temporary directory, or code not running on a named test thread, falls
/// back to a suffix of the whole path.
fn rule_pack_suffix(path: &Path) -> String {
    let thread = std::thread::current();
    let test = thread.name().filter(|name| *name != "main");
    let mut components = path.components();
    let in_temp_dir = components
        .by_ref()
        .any(|component| component.as_os_str().to_string_lossy().starts_with(".tmp"));
    let fixture = components.as_path();
    let identity = match test {
        Some(test) if in_temp_dir => {
            let binary = std::env::current_exe()
                .ok()
                .and_then(|exe| {
                    exe.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            format!("{binary}\0{test}\0{}", fixture.to_string_lossy())
        }
        _ => path.to_string_lossy().into_owned(),
    };
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn stdout_json(assert: assert_cmd::assert::Assert) -> serde_json::Value {
    let stdout = String::from_utf8(assert.get_output().stdout.clone())
        .expect("polint stdout should be valid UTF-8");
    serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout was not parseable JSON: {error}\nstdout:\n{stdout}"))
}

fn diagnostic_has_evidence(diagnostic: &serde_json::Value, label: &str, value: &str) -> bool {
    diagnostic["evidence"].as_array().is_some_and(|evidence| {
        evidence.iter().any(|item| {
            item["label"] == label
                && item["value"]
                    .as_str()
                    .is_some_and(|actual| actual.contains(value))
        })
    })
}

fn diagnostics_for_rule<'a>(
    value: &'a serde_json::Value,
    rule_id: &str,
) -> Vec<&'a serde_json::Value> {
    value["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("expected diagnostics array: {value:?}"))
        .iter()
        .filter(|diagnostic| diagnostic["rule_id"] == rule_id)
        .collect()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("polint crate should live under crates/")
        .to_path_buf()
}

fn polint_cmd() -> Command {
    let mut command = Command::cargo_bin("polint").unwrap();
    command.env("CARGO_INCREMENTAL", "0");
    command.env(
        "CARGO_TARGET_DIR",
        repo_root().join("target/polint-cli-test-cargo"),
    );
    command.env(
        "POLINT_RULES_TARGET_DIR",
        repo_root().join("target/polint-cli-test-rules"),
    );
    command.env("POLINT_RULES_PROFILE", "dev");
    command.env("POLINT_CACHE_STORE", "off");
    command.env("POLINT_FACT_CACHE", "local");
    command
}

const MATRIX_REL: &str = "tests/capability-matrix/matrix.toml";
const FIXTURES_REL: &str = "tests/capability-matrix/fixtures";
const EXPECTED_SCHEMA: &str = "polint-capability-matrix-1";
const PRESENT_MESSAGE: &str = "capability present";

/// Every typed fact view re-exported by `polint::sdk::prelude`.
const PRELUDE_FACT_VIEWS: &[&str] = &[
    "BranchObligations",
    "CallGraph",
    "Calls",
    "Cfg",
    "ChangedFiles",
    "ComplexityMetrics",
    "ControlFlow",
    "CoverageFacts",
    "DataFlow",
    "Events",
    "FileMetrics",
    "FunctionMetrics",
    "Functions",
    "GoTests",
    "Imports",
    "JsxAttributes",
    "ModuleGraphFacts",
    "Packages",
    "References",
    "ResolvedImports",
    "SourceFiles",
    "StringLiterals",
    "Symbols",
    "TestSuiteMetrics",
    "TsClasses",
    "TsComponents",
];

#[derive(Debug, Deserialize)]
struct MatrixFile {
    schema: String,
    languages: Vec<String>,
    cell: Vec<MatrixCell>,
}

#[derive(Debug, Deserialize, Clone)]
struct MatrixCell {
    view: String,
    language: String,
    status: String,
    #[serde(default)]
    fixture: Option<String>,
}

fn matrix_path() -> PathBuf {
    repo_root().join(MATRIX_REL)
}

fn load_matrix() -> MatrixFile {
    let path = matrix_path();
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    let matrix: MatrixFile = toml::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()));
    assert_eq!(
        matrix.schema,
        EXPECTED_SCHEMA,
        "{} schema must be {EXPECTED_SCHEMA}",
        path.display()
    );
    matrix
}

fn copy_dir(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap_or_else(|err| {
        panic!("create {}: {err}", destination.display());
    });
    for entry in
        fs::read_dir(source).unwrap_or_else(|err| panic!("read {}: {err}", source.display()))
    {
        let entry = entry.expect("read fixture entry");
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if from.is_dir() {
            copy_dir(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap_or_else(|err| {
                panic!("copy {} -> {}: {err}", from.display(), to.display());
            });
        }
    }
}

fn point_rule_pack_at_local_polint(root: &Path) {
    let manifest_path = root.join(".polint/rules/Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    let dep_line = format!(
        r#"polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}"#
    );
    let rewritten = manifest
        .lines()
        .map(|line| {
            if line.starts_with("polint = ") {
                dep_line.clone()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&manifest_path, format!("{rewritten}\n")).unwrap();
    uniquify_rule_pack_manifest(&manifest_path);
}

fn write_probe_rule_pack(root: &Path) {
    let rules_dir = root.join(".polint/rules");
    fs::create_dir_all(rules_dir.join("src")).unwrap();
    write_file(
        &rules_dir.join("Cargo.toml"),
        r#"[package]
name = "polint-local-rules"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
polint = "0.0.0"

[workspace]
"#,
    );
    write_file(
        &rules_dir.join("src/main.rs"),
        r#"use std::process::ExitCode;

use polint::runner;

mod probes;

fn main() -> ExitCode {
    runner::run_cli(probes::all_rules())
}
"#,
    );
    write_file(&rules_dir.join("src/probes.rs"), PROBE_RULES_RS);
    point_rule_pack_at_local_polint(root);
}

const PROBE_RULES_RS: &str = r#"use polint::sdk::prelude::*;

fn present(ctx: &mut RuleCtx<'_>, view: &str, count: usize) {
    if count == 0 {
        return;
    }
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "capability present",
        )
        .with_evidence("view", view.to_string())
        .with_evidence("count", count.to_string()),
    );
}

#[polint::rule(id = "matrix/SourceFiles", description = "Probe SourceFiles", severity = "info")]
fn probe_source_files(ctx: &mut RuleCtx<'_>, files: SourceFiles<'_>) -> RuleResult {
    let count = files
        .iter()
        .filter(|file| !file.relative_path.is_empty())
        .count();
    present(ctx, "SourceFiles", count);
    Ok(())
}

#[polint::rule(id = "matrix/Packages", description = "Probe Packages", severity = "info")]
fn probe_packages(ctx: &mut RuleCtx<'_>, packages: Packages<'_>) -> RuleResult {
    let count = packages
        .iter()
        .filter(|package| !package.name.is_empty())
        .count();
    present(ctx, "Packages", count);
    Ok(())
}

#[polint::rule(id = "matrix/Functions", description = "Probe Functions", severity = "info")]
fn probe_functions(ctx: &mut RuleCtx<'_>, functions: Functions<'_>) -> RuleResult {
    let count = functions
        .iter()
        .filter(|function| !function.name.is_empty())
        .count();
    present(ctx, "Functions", count);
    Ok(())
}

#[polint::rule(id = "matrix/FileMetrics", description = "Probe FileMetrics", severity = "info")]
fn probe_file_metrics(ctx: &mut RuleCtx<'_>, metrics: FileMetrics<'_>) -> RuleResult {
    let count = metrics.iter().filter(|metric| metric.line_count > 0).count();
    present(ctx, "FileMetrics", count);
    Ok(())
}

#[polint::rule(
    id = "matrix/FunctionMetrics",
    description = "Probe FunctionMetrics",
    severity = "info"
)]
fn probe_function_metrics(ctx: &mut RuleCtx<'_>, metrics: FunctionMetrics<'_>) -> RuleResult {
    let count = metrics
        .iter()
        .filter(|metric| metric.line_count > 0 && !metric.name.is_empty())
        .count();
    present(ctx, "FunctionMetrics", count);
    Ok(())
}

#[polint::rule(
    id = "matrix/ComplexityMetrics",
    description = "Probe ComplexityMetrics",
    severity = "info"
)]
fn probe_complexity_metrics(ctx: &mut RuleCtx<'_>, metrics: ComplexityMetrics<'_>) -> RuleResult {
    let count = metrics
        .iter()
        .filter(|metric| metric.cyclomatic_complexity >= 1 && !metric.name.is_empty())
        .count();
    present(ctx, "ComplexityMetrics", count);
    Ok(())
}

#[polint::rule(id = "matrix/Imports", description = "Probe Imports", severity = "info")]
fn probe_imports(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    let count = imports.iter().filter(|import| !import.path.is_empty()).count();
    present(ctx, "Imports", count);
    Ok(())
}

#[polint::rule(
    id = "matrix/ResolvedImports",
    description = "Probe ResolvedImports",
    severity = "info"
)]
fn probe_resolved_imports(ctx: &mut RuleCtx<'_>, imports: ResolvedImports<'_>) -> RuleResult {
    present(ctx, "ResolvedImports", imports.iter().count());
    Ok(())
}

#[polint::rule(
    id = "matrix/ModuleGraphFacts",
    description = "Probe ModuleGraphFacts",
    severity = "info"
)]
fn probe_module_graph(ctx: &mut RuleCtx<'_>, graph: ModuleGraphFacts<'_>) -> RuleResult {
    let count = graph.nodes().len();
    present(ctx, "ModuleGraphFacts", count);
    Ok(())
}

#[polint::rule(id = "matrix/Symbols", description = "Probe Symbols", severity = "info")]
fn probe_symbols(ctx: &mut RuleCtx<'_>, symbols: Symbols<'_>) -> RuleResult {
    let count = symbols.iter().filter(|symbol| !symbol.name.is_empty()).count();
    present(ctx, "Symbols", count);
    Ok(())
}

#[polint::rule(id = "matrix/References", description = "Probe References", severity = "info")]
fn probe_references(ctx: &mut RuleCtx<'_>, references: References<'_>) -> RuleResult {
    present(ctx, "References", references.iter().count());
    Ok(())
}

#[polint::rule(
    id = "matrix/BranchObligations",
    description = "Probe BranchObligations",
    severity = "info"
)]
fn probe_branches(ctx: &mut RuleCtx<'_>, branches: BranchObligations<'_>) -> RuleResult {
    present(ctx, "BranchObligations", branches.iter().count());
    Ok(())
}

#[polint::rule(id = "matrix/GoTests", description = "Probe GoTests", severity = "info")]
fn probe_go_tests(ctx: &mut RuleCtx<'_>, tests: GoTests<'_>) -> RuleResult {
    let count = tests.iter().filter(|test| !test.name.is_empty()).count();
    present(ctx, "GoTests", count);
    Ok(())
}

#[polint::rule(id = "matrix/TsComponents", description = "Probe TsComponents", severity = "info")]
fn probe_ts_components(ctx: &mut RuleCtx<'_>, components: TsComponents<'_>) -> RuleResult {
    let count = components
        .iter()
        .filter(|component| !component.name.is_empty())
        .count();
    present(ctx, "TsComponents", count);
    Ok(())
}

#[polint::rule(id = "matrix/TsClasses", description = "Probe TsClasses", severity = "info")]
fn probe_ts_classes(ctx: &mut RuleCtx<'_>, classes: TsClasses<'_>) -> RuleResult {
    let count = classes.iter().filter(|class| !class.name.is_empty()).count();
    present(ctx, "TsClasses", count);
    Ok(())
}

#[polint::rule(
    id = "matrix/StringLiterals",
    description = "Probe StringLiterals",
    severity = "info"
)]
fn probe_string_literals(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    present(ctx, "StringLiterals", literals.iter().count());
    Ok(())
}

#[polint::rule(
    id = "matrix/JsxAttributes",
    description = "Probe JsxAttributes",
    severity = "info"
)]
fn probe_jsx_attributes(ctx: &mut RuleCtx<'_>, attrs: JsxAttributes<'_>) -> RuleResult {
    let count = attrs.iter().filter(|attr| !attr.name.is_empty()).count();
    present(ctx, "JsxAttributes", count);
    Ok(())
}

#[polint::rule(id = "matrix/Events", description = "Probe Events", severity = "info")]
fn probe_events(ctx: &mut RuleCtx<'_>, events: Events<'_>) -> RuleResult {
    let count = events.matching(EventPattern::call("dangerous")).len();
    present(ctx, "Events", count);
    Ok(())
}

#[polint::rule(id = "matrix/Calls", description = "Probe Calls", severity = "info")]
fn probe_calls(ctx: &mut RuleCtx<'_>, calls: Calls<'_>) -> RuleResult {
    let mut query = ReachQuery::new(EventPattern::call("dangerous"));
    query.roots = vec![EventPattern::call("main")];
    query.max_depth = 8;
    query.max_paths = 8;
    let count = calls.forbidden_reachable(query).len();
    present(ctx, "Calls", count);
    Ok(())
}

#[polint::rule(id = "matrix/ControlFlow", description = "Probe ControlFlow", severity = "info")]
fn probe_control_flow(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>) -> RuleResult {
    let mut guard = GuardQuery::new(
        EventPattern::call("writeBalance"),
        GuardPattern::call_any(["authorize"]),
    );
    guard.max_paths = 8;
    let count = control.missing_guard(guard).len();
    present(ctx, "ControlFlow", count);
    Ok(())
}

#[polint::rule(id = "matrix/DataFlow", description = "Probe DataFlow", severity = "info")]
fn probe_data_flow(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let mut query = FlowQuery::new(
        SourcePattern::secret_like(["token"]),
        SinkPattern::logger(),
    );
    query.barriers = BarrierPattern::call_any(["redact"]);
    query.minimum_precision = PolicyPrecision::Heuristic;
    query.max_paths = 8;
    let count = flow.forbidden(query).len();
    present(ctx, "DataFlow", count);
    Ok(())
}

pub(crate) fn all_rules() -> Vec<Rule> {
    vec![
        probe_source_files(),
        probe_packages(),
        probe_functions(),
        probe_file_metrics(),
        probe_function_metrics(),
        probe_complexity_metrics(),
        probe_imports(),
        probe_resolved_imports(),
        probe_module_graph(),
        probe_symbols(),
        probe_references(),
        probe_branches(),
        probe_go_tests(),
        probe_ts_components(),
        probe_ts_classes(),
        probe_string_literals(),
        probe_jsx_attributes(),
        probe_events(),
        probe_calls(),
        probe_control_flow(),
        probe_data_flow(),
    ]
}
"#;

fn write_language_workspace(root: &Path, language: &str, fixture_name: &str) {
    let fixture = repo_root().join(FIXTURES_REL).join(fixture_name);
    assert!(
        fixture.is_dir(),
        "missing fixture directory {}",
        fixture.display()
    );

    let include = match language {
        "go" => r#"["**/*.go"]"#,
        "typescript" => r#"["**/*.ts", "**/*.tsx"]"#,
        other => panic!("unsupported matrix language `{other}`"),
    };
    // GoTests is syntax-extracted from `_test.go`. Keep include_tests=false so the
    // Go symbol sidecar does not load synthetic `.test` packages whose CompiledGoFiles
    // point into the go-build cache (absolute paths rejected by path validation).
    let language_section = match language {
        "go" => "\n[languages.go]\ninclude_tests = false\n",
        _ => "",
    };
    write_file(
        &root.join(".polint.toml"),
        &format!(
            r#"
[workspace]
include = {include}
exclude = []
{language_section}
[rules]
paths = [".polint/rules"]
"#
        ),
    );

    let src = root.join("src");
    copy_dir(&fixture, &src);
    if language == "go" {
        let go_mod_src = src.join("go.mod");
        if go_mod_src.is_file() {
            fs::rename(&go_mod_src, root.join("go.mod")).expect("move go.mod to root");
        }
        // Fixture util/ must live at the module root for example.com/.../util imports.
        let util_src = src.join("util");
        if util_src.is_dir() {
            copy_dir(&util_src, &root.join("util"));
            fs::remove_dir_all(&util_src).expect("remove nested util");
        }
    }

    write_probe_rule_pack(root);
}

fn present_views(report: &serde_json::Value) -> BTreeSet<String> {
    let mut views = BTreeSet::new();
    let diagnostics = report["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("expected diagnostics array: {report:#?}"));
    for diagnostic in diagnostics {
        let rule_id = diagnostic["rule_id"].as_str().unwrap_or_default();
        if !rule_id.starts_with("matrix/") {
            continue;
        }
        if diagnostic["message"] != PRESENT_MESSAGE {
            continue;
        }
        let Some(evidence) = diagnostic["evidence"].as_array() else {
            continue;
        };
        for item in evidence {
            if item["label"] == "view"
                && let Some(view) = item["value"].as_str()
            {
                views.insert(view.to_string());
            }
        }
    }
    views
}

fn run_language_matrix(language: &str, cells: &[MatrixCell]) {
    let supported: Vec<_> = cells
        .iter()
        .filter(|cell| cell.language == language && cell.status == "supported")
        .collect();
    if supported.is_empty() {
        return;
    }

    let fixture_name = supported[0]
        .fixture
        .as_deref()
        .unwrap_or_else(|| panic!("supported {language} cells require fixture"));
    for cell in &supported {
        assert_eq!(
            cell.fixture.as_deref(),
            Some(fixture_name),
            "all supported {language} cells must share one language fixture"
        );
    }

    let temp = tempfile::tempdir().expect("tempdir");
    write_language_workspace(temp.path(), language, fixture_name);

    let report = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let found = present_views(&report);
    let mut missing = Vec::new();
    for cell in supported {
        if !found.contains(&cell.view) {
            missing.push(cell.view.clone());
        }
    }
    assert!(
        missing.is_empty(),
        "capability matrix missing non-empty well-formed data for {language}: {missing:?}\nfound={found:?}\nreport={report:#?}"
    );

    let capability_diags = diagnostics_for_rule(&report, "polint/capability");
    for cell in cells
        .iter()
        .filter(|cell| cell.language == language && cell.status == "supported")
    {
        let blocked = capability_diags.iter().any(|diagnostic| {
            diagnostic_has_evidence(diagnostic, "view", &cell.view)
                || diagnostic_has_evidence(diagnostic, "rule", &format!("matrix/{}", cell.view))
        });
        assert!(
            !blocked,
            "supported cell {}×{} must not be blocked by polint/capability: {report:#?}",
            cell.view, language
        );
    }
}

fn review_git_available() -> bool {
    StdCommand::new("git")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn review_run_git(dir: &Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("git {args:?}: {err}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn review_git_init_identity(dir: &Path) {
    review_run_git(dir, &["init", "--quiet"]);
    review_run_git(dir, &["config", "user.email", "matrix@example.com"]);
    review_run_git(dir, &["config", "user.name", "Matrix"]);
    review_run_git(dir, &["config", "commit.gpgsign", "false"]);
}

fn review_git_commit_all(dir: &Path, message: &str) -> String {
    review_run_git(dir, &["add", "-A"]);
    review_run_git(dir, &["commit", "--quiet", "-m", message]);
    let out = StdCommand::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git rev-parse");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_review_probe_repo(root: &Path, language: &str) {
    let (include, source_path, source_body, changed_body) = match language {
        "go" => (
            r#"["**/*.go"]"#,
            "src/main.go",
            "package app\n\nfunc main() {}\n",
            "package app\n\nfunc main() {\n\t_ = 1\n}\n",
        ),
        "typescript" => (
            r#"["**/*.ts"]"#,
            "src/main.ts",
            "export function main(): void {}\n",
            "export function main(): void {\n  const x = 1;\n  void x;\n}\n",
        ),
        other => panic!("unsupported review language `{other}`"),
    };

    write_file(
        &root.join(".polint.toml"),
        &format!(
            r#"
[workspace]
include = {include}
exclude = []

[rules]
paths = [".polint/rules"]
"#
        ),
    );

    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#
        ),
    );
    uniquify_rule_pack_manifest(&root.join(".polint/rules/Cargo.toml"));
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "matrix/ChangedFiles",
    description = "Probe ChangedFiles",
    severity = "info",
    kind = "review"
)]
fn probe_changed_files(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let Some(changed) = changes.iter().next() else {
        return Ok(());
    };
    // Anchor on a changed path/line so default review diff-gating keeps the probe.
    let line = changed
        .lines()
        .first()
        .map(|(start, _)| *start)
        .unwrap_or(1)
        .max(1);
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            changed.path(),
            DiagnosticRange::point(line, 1),
            "capability present",
        )
        .with_evidence("view", "ChangedFiles")
        .with_evidence("count", changes.iter().count().to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![probe_changed_files()])
}
"#,
    );

    write_file(&root.join(source_path), source_body);
    review_git_init_identity(root);
    let base = review_git_commit_all(root, "base");
    write_file(&root.join(source_path), changed_body);
    review_git_commit_all(root, "change");

    let report = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["review", &base, "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let found = present_views(&report);
    assert!(
        found.contains("ChangedFiles"),
        "ChangedFiles×{language} must report non-empty changeset under review: {report:#?}"
    );
}

#[test]
fn capability_matrix_inventory_covers_full_prelude() {
    let matrix = load_matrix();
    let languages: BTreeSet<_> = matrix.languages.iter().cloned().collect();
    assert_eq!(
        languages,
        BTreeSet::from(["go".to_string(), "typescript".to_string()]),
        "matrix languages must be go and typescript"
    );

    let mut by_view: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for cell in &matrix.cell {
        assert!(
            languages.contains(&cell.language),
            "cell language `{}` not declared in languages",
            cell.language
        );
        assert!(
            matches!(
                cell.status.as_str(),
                "supported" | "unsupported" | "reserved" | "review_only"
            ),
            "unknown status `{}` for {}×{}",
            cell.status,
            cell.view,
            cell.language
        );
        if cell.status == "supported" || cell.status == "review_only" {
            assert!(
                cell.fixture
                    .as_ref()
                    .is_some_and(|fixture| !fixture.is_empty()),
                "supported/review_only cell {}×{} requires fixture",
                cell.view,
                cell.language
            );
        }
        by_view
            .entry(cell.view.clone())
            .or_default()
            .insert(cell.language.clone());
    }

    let expected: BTreeSet<_> = PRELUDE_FACT_VIEWS
        .iter()
        .map(|view| (*view).to_string())
        .collect();
    let declared: BTreeSet<_> = by_view.keys().cloned().collect();
    let missing: Vec<_> = expected.difference(&declared).cloned().collect();
    let extra: Vec<_> = declared.difference(&expected).cloned().collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "prelude fact-view inventory mismatch\n  missing from matrix: {missing:?}\n  extra in matrix: {extra:?}"
    );

    for view in PRELUDE_FACT_VIEWS {
        let langs = by_view
            .get(*view)
            .unwrap_or_else(|| panic!("missing view {view}"));
        assert_eq!(
            langs, &languages,
            "view `{view}` must declare a cell for every matrix language"
        );
    }
}

#[test]
fn capability_matrix_go_supported_views_are_non_empty() {
    let matrix = load_matrix();
    run_language_matrix("go", &matrix.cell);
}

#[test]
fn capability_matrix_typescript_supported_views_are_non_empty() {
    let matrix = load_matrix();
    run_language_matrix("typescript", &matrix.cell);
}

#[test]
fn capability_matrix_changed_files_review_only() {
    if !review_git_available() {
        eprintln!("skipping ChangedFiles matrix cell; git not on PATH");
        return;
    }
    let matrix = load_matrix();
    let review_cells: Vec<_> = matrix
        .cell
        .iter()
        .filter(|cell| cell.view == "ChangedFiles" && cell.status == "review_only")
        .collect();
    assert_eq!(
        review_cells.len(),
        2,
        "ChangedFiles must be review_only for both languages"
    );

    for cell in review_cells {
        let temp = tempfile::tempdir().expect("tempdir");
        write_review_probe_repo(temp.path(), &cell.language);
    }
}

/// Rule pack for the thin-SDK parity run: one rule per public fact view.
///
/// Each rule calls every query method of its view and reports, per method, the
/// number of items returned and an FNV-1a digest of their debug rendering;
/// policy views report each answer as a diagnostic of its own. A view that a
/// thin host sees empty, truncated, or joined against a missing section
/// reports a different count, digest, or answer than the embedded engine.
/// File and function identities are probed by number or taken from the view
/// itself, so a rule requests no view besides the one it checks unless the
/// view's own queries are keyed by function.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
const PARITY_RULES_RS: &str = r#"use std::fmt::Debug;
use std::process::ExitCode;

use polint::sdk::prelude::*;

fn digest<I>(items: I) -> String
where
    I: IntoIterator,
    I::Item: Debug,
{
    let mut count = 0_usize;
    let mut hash = 0xcbf29ce484222325_u64;
    for item in items {
        count += 1;
        for byte in without_key_handles(&format!("{item:?}\n")).bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{count}:{hash:016x}")
}

/// A `StableKeyId` number is a handle valid within one run (a warm run interns
/// keys in another order); the key's text, digested through the views'
/// `stable_key` queries, is its identity.
fn without_key_handles(text: &str) -> String {
    const HANDLE: &str = "StableKeyId(";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(HANDLE) {
        out.push_str(&rest[..at + HANDLE.len()]);
        rest = rest[at + HANDLE.len()..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out.push_str(rest);
    out
}

fn report(ctx: &mut RuleCtx<'_>, view: &str, parts: Vec<(&str, String)>) {
    let mut diagnostic = Diagnostic::info(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        format!("{view} parity"),
    );
    for (label, value) in parts {
        diagnostic = diagnostic.with_evidence(label, value);
    }
    ctx.report(diagnostic);
}

// Policy answers carry structured evidence whose in-memory key order is a
// build detail; each answer is reported as its own diagnostic so the run
// output compares them in their written form.
fn report_violations(ctx: &mut RuleCtx<'_>, query: &str, violations: &[PolicyViolation]) -> String {
    for violation in violations {
        let diagnostic = violation.diagnostic(ctx.rule_id(), format!("{query} violation"));
        ctx.report(diagnostic);
    }
    format!("{}:reported", violations.len())
}

fn report_results(ctx: &mut RuleCtx<'_>, query: &str, results: &[PolicyResult]) -> String {
    for result in results {
        let message = format!("{query} {:?} {:?} {:?}", result.outcome(), result.status(), result.precision());
        let diagnostic = result.diagnostic(ctx.rule_id(), message.clone()).unwrap_or_else(|| {
            Diagnostic::info(ctx.rule_id(), result.file(), result.range(), message)
        });
        ctx.report(diagnostic);
    }
    format!("{}:reported", results.len())
}

fn report_flows(ctx: &mut RuleCtx<'_>, query: &str, answer: &FlowAnswer) -> String {
    for flow in &answer.flows {
        let diagnostic = flow.diagnostic(ctx.rule_id(), format!("{query} flow"));
        ctx.report(diagnostic.with_evidence("flow", format!("{flow:?}")));
    }
    format!("{}:reported", answer.flows.len())
}

fn file_ids() -> impl Iterator<Item = FileId> {
    (0..64).map(FileId)
}

// `SourceFile` caches derived line indexes lazily, so its debug rendering
// depends on earlier calls; render the public fields instead.
fn file_key(file: &SourceFile) -> String {
    format!(
        "{:?}|{}|{}|{:?}|{}|{}",
        file.id,
        file.path.display(),
        file.relative_path,
        file.language,
        file.content_hash,
        file.source
    )
}

const LANGUAGES: [Language; 5] = [
    Language::Go,
    Language::TypeScript,
    Language::Tsx,
    Language::JavaScript,
    Language::Jsx,
];

#[polint::rule(id = "parity/SourceFiles", description = "SourceFiles parity", severity = "info")]
fn source_files(ctx: &mut RuleCtx<'_>, files: SourceFiles<'_>) -> RuleResult {
    let by_path_hits: Vec<Option<String>> = files
        .iter()
        .map(|file| files.by_path(&file.relative_path).map(file_key))
        .chain(std::iter::once(
            files.by_path("no/such/file.ts").map(file_key),
        ))
        .collect();
    report(ctx, "SourceFiles", vec![
        ("all", digest(files.all().iter().map(file_key))),
        ("iter", digest(files.iter().map(file_key))),
        ("get", digest(file_ids().map(|id| files.get(id).map(file_key)))),
        ("by_path", digest(by_path_hits)),
        ("language", digest(file_ids().map(|id| files.language(id)))),
        ("path_for", digest(file_ids().map(|id| files.path_for(id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/Packages", description = "Packages parity", severity = "info")]
fn packages(ctx: &mut RuleCtx<'_>, packages: Packages<'_>) -> RuleResult {
    report(ctx, "Packages", vec![
        ("all", digest(packages.all())),
        ("iter", digest(packages.iter())),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/Functions", description = "Functions parity", severity = "info")]
fn functions(ctx: &mut RuleCtx<'_>, functions: Functions<'_>) -> RuleResult {
    report(ctx, "Functions", vec![
        ("all", digest(functions.all())),
        ("iter", digest(functions.iter())),
        ("for_file", digest(file_ids().flat_map(|id| functions.for_file(id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/FileMetrics", description = "FileMetrics parity", severity = "info")]
fn file_metrics(ctx: &mut RuleCtx<'_>, metrics: FileMetrics<'_>) -> RuleResult {
    report(ctx, "FileMetrics", vec![
        ("all", digest(metrics.all())),
        ("iter", digest(metrics.iter())),
        ("get", digest(file_ids().map(|id| metrics.get(id)))),
        ("for_language", digest(LANGUAGES.into_iter().flat_map(|language| metrics.for_language(language)))),
        ("over_line_count", digest(metrics.over_line_count(5))),
        ("over_byte_count", digest(metrics.over_byte_count(80))),
        ("over_function_count", digest(metrics.over_function_count(1))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/FunctionMetrics", description = "FunctionMetrics parity", severity = "info")]
fn function_metrics(ctx: &mut RuleCtx<'_>, metrics: FunctionMetrics<'_>) -> RuleResult {
    report(ctx, "FunctionMetrics", vec![
        ("all", digest(metrics.all())),
        ("iter", digest(metrics.iter())),
        ("for_file", digest(file_ids().flat_map(|id| metrics.for_file(id)))),
        ("get", digest(metrics.iter().map(|metric| metrics.get(metric.function)))),
        ("over_line_count", digest(metrics.over_line_count(3))),
        ("over_byte_count", digest(metrics.over_byte_count(40))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/ComplexityMetrics", description = "ComplexityMetrics parity", severity = "info")]
fn complexity_metrics(ctx: &mut RuleCtx<'_>, metrics: ComplexityMetrics<'_>) -> RuleResult {
    report(ctx, "ComplexityMetrics", vec![
        ("all", digest(metrics.all())),
        ("iter", digest(metrics.iter())),
        ("for_file", digest(file_ids().flat_map(|id| metrics.for_file(id)))),
        ("get", digest(metrics.iter().map(|metric| metrics.get(metric.function)))),
        ("over", digest(metrics.over(1))),
        ("over_complexity", digest(metrics.over_complexity(1))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/Imports", description = "Imports parity", severity = "info")]
fn imports(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    report(ctx, "Imports", vec![
        ("all", digest(imports.all())),
        ("iter", digest(imports.iter())),
        ("for_file", digest(file_ids().flat_map(|id| imports.for_file(id)))),
        ("edges", digest(imports.edges().map(|(file, import)| (file_key(file), import)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/ResolvedImports", description = "ResolvedImports parity", severity = "info")]
fn resolved_imports(ctx: &mut RuleCtx<'_>, resolved: ResolvedImports<'_>) -> RuleResult {
    let mut specifiers = vec!["./util".to_string(), "./widget".to_string(), "log".to_string()];
    specifiers.push("example.com/capability-matrix/util".to_string());
    report(ctx, "ResolvedImports", vec![
        ("all", digest(resolved.all())),
        ("iter", digest(resolved.iter())),
        ("for_file", digest(file_ids().flat_map(|id| resolved.for_file(id)))),
        ("resolved_for_file", digest(file_ids().flat_map(|id| resolved.resolved_for_file(id)))),
        ("by_specifier", digest(specifiers.iter().flat_map(|specifier| resolved.by_specifier(specifier)))),
        ("unresolved", digest(resolved.unresolved())),
        ("dynamic", digest(resolved.dynamic())),
        ("unsupported", digest(resolved.unsupported())),
        ("unresolved_for_file", digest(file_ids().flat_map(|id| resolved.unresolved_for_file(id)))),
        ("for_import", digest(resolved.iter().map(|fact| resolved.for_import(fact.import)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/ModuleGraphFacts", description = "ModuleGraphFacts parity", severity = "info")]
fn module_graph(ctx: &mut RuleCtx<'_>, graph: ModuleGraphFacts<'_>) -> RuleResult {
    let mut labels: Vec<&str> = graph.nodes().iter().map(|node| node.label.as_str()).collect();
    labels.extend(["main", "util", "app"]);
    let files: Vec<FileId> = file_ids().take(16).collect();
    report(ctx, "ModuleGraphFacts", vec![
        ("nodes", digest(graph.nodes())),
        ("edges", digest(graph.edges())),
        ("node_for_file", digest(file_ids().map(|id| graph.node_for_file(id)))),
        ("nodes_for_package", digest(labels.iter().flat_map(|label| graph.nodes_for_package(label)))),
        ("edges_from_file", digest(file_ids().flat_map(|id| graph.edges_from_file(id)))),
        ("imports_between", digest(files.iter().flat_map(|from| files.iter().flat_map(move |to| graph.imports_between(*from, *to))))),
        ("outgoing", digest(graph.nodes().iter().flat_map(|node| graph.outgoing(node.id)))),
        ("incoming", digest(graph.nodes().iter().flat_map(|node| graph.incoming(node.id)))),
        ("dependency_status", digest(graph.edges().iter().map(|edge| graph.dependency_status(edge)))),
        ("reachable_from", digest(graph.nodes().iter().map(|node| graph.reachable_from(node.id)))),
    ]);
    Ok(())
}

const SYMBOL_KINDS: [SymbolKind; 6] = [
    SymbolKind::Function,
    SymbolKind::Method,
    SymbolKind::Class,
    SymbolKind::Variable,
    SymbolKind::Constant,
    SymbolKind::Import,
];

#[polint::rule(id = "parity/Symbols", description = "Symbols parity", severity = "info")]
fn symbols(ctx: &mut RuleCtx<'_>, symbols: Symbols<'_>) -> RuleResult {
    let names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
    let definitions: Vec<&DefinitionFact> = file_ids().flat_map(|id| symbols.definitions_in_file(id)).collect();
    report(ctx, "Symbols", vec![
        ("all", digest(symbols.all())),
        ("iter", digest(symbols.iter())),
        ("get", digest(symbols.iter().map(|symbol| symbols.get(symbol.id)))),
        ("stable_key", digest(symbols.iter().map(|symbol| symbols.stable_key(symbol)))),
        ("definition_stable_key", digest(definitions.iter().map(|definition| symbols.definition_stable_key(definition)))),
        ("for_file", digest(file_ids().flat_map(|id| symbols.for_file(id)))),
        ("by_name", digest(names.iter().flat_map(|name| symbols.by_name(name)))),
        ("by_kind", digest(SYMBOL_KINDS.into_iter().flat_map(|kind| symbols.by_kind(kind)))),
        ("exported_by_name", digest(names.iter().flat_map(|name| symbols.exported_by_name(name)))),
        ("definitions_in_file", digest(&definitions)),
        ("definition", digest(symbols.iter().map(|symbol| symbols.definition(symbol.id)))),
        ("definitions", digest(symbols.iter().flat_map(|symbol| symbols.definitions(symbol.id)))),
        ("exported", digest(symbols.exported())),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/References", description = "References parity", severity = "info")]
fn references(ctx: &mut RuleCtx<'_>, references: References<'_>) -> RuleResult {
    let names: Vec<&str> = references.iter().map(|reference| reference.name.as_str()).collect();
    let targets: Vec<SymbolId> = references.iter().filter_map(|reference| reference.target).collect();
    report(ctx, "References", vec![
        ("all", digest(references.all())),
        ("iter", digest(references.iter())),
        ("stable_key", digest(references.iter().map(|reference| references.stable_key(reference)))),
        ("to", digest(targets.iter().flat_map(|target| references.to(*target)))),
        ("for_file", digest(file_ids().flat_map(|id| references.for_file(id)))),
        ("unresolved", digest(references.unresolved())),
        ("ambiguous", digest(references.ambiguous())),
        ("resolved", digest(references.resolved())),
        ("by_name", digest(names.iter().flat_map(|name| references.by_name(name)))),
        ("unresolved_by_name", digest(names.iter().flat_map(|name| references.unresolved_by_name(name)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/ReferencesToSymbols", description = "References to symbols parity", severity = "info")]
fn references_to_symbols(ctx: &mut RuleCtx<'_>, symbols: Symbols<'_>, references: References<'_>) -> RuleResult {
    report(ctx, "References", vec![
        ("to_any", digest(references.to_any(symbols.iter()))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/BranchObligations", description = "BranchObligations parity", severity = "info")]
fn branches(ctx: &mut RuleCtx<'_>, branches: BranchObligations<'_>) -> RuleResult {
    report(ctx, "BranchObligations", vec![
        ("all", digest(branches.all())),
        ("iter", digest(branches.iter())),
        ("for_file", digest(file_ids().flat_map(|id| branches.for_file(id)))),
        ("for_function", digest(branches.iter().filter_map(|branch| branch.function).flat_map(|function| branches.for_function(function)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/GoTests", description = "GoTests parity", severity = "info")]
fn go_tests(ctx: &mut RuleCtx<'_>, tests: GoTests<'_>) -> RuleResult {
    report(ctx, "GoTests", vec![
        ("all", digest(tests.all())),
        ("iter", digest(tests.iter())),
        ("for_file", digest(file_ids().flat_map(|id| tests.for_file(id)))),
        ("related_for_file", digest(file_ids().map(|id| tests.related_for_file(id)))),
        ("collect_go_tests", digest(file_ids().flat_map(|id| collect_go_tests(tests, id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/GoTypeDecls", description = "GoTypeDecls parity", severity = "info")]
fn go_type_decls(ctx: &mut RuleCtx<'_>, decls: GoTypeDecls<'_>) -> RuleResult {
    report(ctx, "GoTypeDecls", vec![
        ("all", digest(decls.all())),
        ("iter", digest(decls.iter())),
        ("for_file", digest(file_ids().flat_map(|id| decls.for_file(id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/TsComponents", description = "TsComponents parity", severity = "info")]
fn ts_components(ctx: &mut RuleCtx<'_>, components: TsComponents<'_>) -> RuleResult {
    report(ctx, "TsComponents", vec![
        ("all", digest(components.all())),
        ("iter", digest(components.iter())),
        ("for_file", digest(file_ids().flat_map(|id| components.for_file(id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/TsClasses", description = "TsClasses parity", severity = "info")]
fn ts_classes(ctx: &mut RuleCtx<'_>, classes: TsClasses<'_>) -> RuleResult {
    report(ctx, "TsClasses", vec![
        ("all", digest(classes.all())),
        ("iter", digest(classes.iter())),
        ("for_file", digest(file_ids().flat_map(|id| classes.for_file(id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/StringLiterals", description = "StringLiterals parity", severity = "info")]
fn string_literals(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    report(ctx, "StringLiterals", vec![
        ("all", digest(literals.all())),
        ("iter", digest(literals.iter())),
        ("for_file", digest(file_ids().flat_map(|id| literals.for_file(id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/JsxAttributes", description = "JsxAttributes parity", severity = "info")]
fn jsx_attributes(ctx: &mut RuleCtx<'_>, attributes: JsxAttributes<'_>) -> RuleResult {
    report(ctx, "JsxAttributes", vec![
        ("all", digest(attributes.all())),
        ("iter", digest(attributes.iter())),
        ("for_file", digest(file_ids().flat_map(|id| attributes.for_file(id)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/CoverageFacts", description = "CoverageFacts parity", severity = "info")]
fn coverage(ctx: &mut RuleCtx<'_>, coverage: CoverageFacts<'_>) -> RuleResult {
    report(ctx, "CoverageFacts", vec![
        ("all", digest(coverage.all())),
        ("iter", digest(coverage.iter())),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/Cfg", description = "Cfg parity", severity = "info")]
fn cfg(ctx: &mut RuleCtx<'_>, _cfg: Cfg<'_>) -> RuleResult {
    report(ctx, "Cfg", Vec::new());
    Ok(())
}

#[polint::rule(id = "parity/TestSuiteMetrics", description = "TestSuiteMetrics parity", severity = "info")]
fn test_suite_metrics(ctx: &mut RuleCtx<'_>, _metrics: TestSuiteMetrics<'_>) -> RuleResult {
    report(ctx, "TestSuiteMetrics", Vec::new());
    Ok(())
}

#[polint::rule(id = "parity/CallGraph", description = "CallGraph parity", severity = "info")]
fn call_graph(ctx: &mut RuleCtx<'_>, graph: CallGraph<'_>) -> RuleResult {
    let mut functions = std::collections::BTreeSet::new();
    for edge in graph.edges() {
        functions.insert(edge.caller);
        if let CallGraphCallee::Function(callee) = edge.callee {
            functions.insert(callee);
        }
    }
    let walk = CallGraphWalk::new(6);
    let exact = CallGraphWalk::new(6).with_min_precision(CallEdgePrecision::Exact);
    let reach = |walk: CallGraphWalk| {
        functions
            .iter()
            .map(|root| {
                let reach = graph.reachable(*root, walk);
                let reached: Vec<FunctionId> = reach.functions().collect();
                let externals: Vec<&str> = reach.externals().collect();
                let paths: Vec<_> = functions.iter().map(|to| reach.path_to(*to)).collect();
                format!("{reached:?}|{externals:?}|{paths:?}")
            })
            .collect::<Vec<_>>()
    };
    report(ctx, "CallGraph", vec![
        ("edges", digest(graph.edges())),
        ("callees", digest(functions.iter().flat_map(|function| graph.callees(*function)))),
        ("callers", digest(functions.iter().flat_map(|function| graph.callers(*function)))),
        ("reachable", digest(reach(walk))),
        ("reachable_exact", digest(reach(exact))),
        ("paths", digest(functions.iter().flat_map(|from| functions.iter().map(move |to| graph.paths(*from, *to, walk, 4))))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/GoTypes", description = "GoTypes parity", severity = "info")]
fn go_types(ctx: &mut RuleCtx<'_>, types: GoTypes<'_>) -> RuleResult {
    let mut names = std::collections::BTreeSet::new();
    for field in types.fields() {
        names.insert(field.owner.to_string());
        names.insert(field.type_name.to_string());
    }
    let mut generics = std::collections::BTreeSet::new();
    for instantiation in types.instantiations() {
        generics.insert(instantiation.generic.to_string());
        names.insert(instantiation.instantiated.to_string());
    }
    for name in [
        "example.com/capability-matrix.Widget",
        "example.com/capability-matrix.Tx",
        "example.com/capability-matrix.ledger",
        "example.com/capability-matrix.Handler",
        "example.com/capability-matrix.Store",
    ] {
        names.insert(name.to_string());
    }
    report(ctx, "GoTypes", vec![
        ("fields", digest(types.fields())),
        ("fields_of", digest(names.iter().flat_map(|name| types.fields_of(name)))),
        ("instantiations", digest(types.instantiations())),
        ("instantiations_of", digest(generics.iter().flat_map(|generic| types.instantiations_of(generic)))),
        ("method_set", digest(names.iter().map(|name| types.method_set(name)))),
        ("implements", digest(names.iter().flat_map(|name| types.implements(name)))),
        ("implementers", digest(names.iter().flat_map(|name| types.implementers(name)))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/GoTypesByFunction", description = "GoTypes by function parity", severity = "info")]
fn go_types_by_function(ctx: &mut RuleCtx<'_>, functions: Functions<'_>, types: GoTypes<'_>) -> RuleResult {
    report(ctx, "GoTypes", vec![
        ("function", digest(functions.iter().map(|function| types.function(function.id)))),
        ("receiver", digest(functions.iter().map(|function| types.receiver(function.id)))),
        ("parameters", digest(functions.iter().flat_map(|function| types.parameters(function.id)))),
    ]);
    Ok(())
}

// A route's derived debug rendering includes engine internals; render the
// public fields.
fn route_key(route: &Route<'_>) -> String {
    let handlers: Vec<RouteFunction<'_>> = route.handlers().collect();
    let middleware: Vec<RouteFunction<'_>> = route.middleware().collect();
    format!(
        "{}|{:?}|{}|{}|{}|{}|{:?}|{}|{:?}|{:?}|{:?}|{handlers:?}|{middleware:?}",
        route.framework,
        route.transport,
        route.method,
        route.path,
        route.path_complete,
        route.registered_path,
        route.name,
        route.middleware_complete,
        route.file,
        route.span,
        route.registered_in
    )
}

#[polint::rule(id = "parity/Routes", description = "Routes parity", severity = "info")]
fn routes(ctx: &mut RuleCtx<'_>, routes: Routes<'_>) -> RuleResult {
    let handlers: std::collections::BTreeSet<FunctionId> = routes
        .iter()
        .flat_map(|route| route.handlers().filter_map(|handler| handler.function).collect::<Vec<_>>())
        .collect();
    report(ctx, "Routes", vec![
        ("iter", digest(routes.iter().map(|route| route_key(&route)))),
        ("http", digest(routes.http().map(|route| route_key(&route)))),
        ("messages", digest(routes.messages().map(|route| route_key(&route)))),
        ("handled_by", digest(handlers.iter().flat_map(|handler| routes.handled_by(*handler).map(|route| route_key(&route))))),
        ("complete", routes.complete().to_string()),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/RoutesServedFrom", description = "Routes served-from parity", severity = "info")]
fn routes_served_from(ctx: &mut RuleCtx<'_>, functions: Functions<'_>, routes: Routes<'_>) -> RuleResult {
    report(ctx, "Routes", vec![
        ("served_from", digest(functions.iter().flat_map(|function| routes.served_from(function.id).map(|route| route_key(&route))))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/OptionalViews", description = "Optional view parity", severity = "info")]
fn optional_views(
    ctx: &mut RuleCtx<'_>,
    graph: Option<CallGraph<'_>>,
    types: Option<GoTypes<'_>>,
    routes: Option<Routes<'_>>,
) -> RuleResult {
    report(ctx, "OptionalViews", vec![
        ("call_graph", digest(graph.into_iter().flat_map(|graph| graph.edges()))),
        ("go_types", digest(types.into_iter().flat_map(|types| types.fields()))),
        ("routes", digest(routes.into_iter().flat_map(|routes| routes.iter().map(|route| route_key(&route))))),
    ]);
    Ok(())
}

#[polint::rule(id = "parity/Events", description = "Events parity", severity = "info")]
fn events(ctx: &mut RuleCtx<'_>, events: Events<'_>) -> RuleResult {
    let mut parts = Vec::new();
    for (label, pattern) in [
        ("dangerous", EventPattern::call("dangerous")),
        ("writeBalance", EventPattern::call("writeBalance")),
        ("log.Println", EventPattern::call("log.Println")),
        ("console.log", EventPattern::call("console.log")),
        ("write_field", EventPattern::write_field("Name")),
    ] {
        let found = events.matching(pattern);
        parts.push((label, report_violations(ctx, label, &found)));
    }
    report(ctx, "Events", parts);
    Ok(())
}

#[polint::rule(id = "parity/Calls", description = "Calls parity", severity = "info")]
fn calls(ctx: &mut RuleCtx<'_>, calls: Calls<'_>) -> RuleResult {
    let mut rooted = ReachQuery::new(EventPattern::call("dangerous"));
    rooted.roots = vec![EventPattern::call("main")];
    rooted.max_depth = 8;
    rooted.max_paths = 8;
    let mut unrooted = ReachQuery::new(EventPattern::call("log.Println"));
    unrooted.max_depth = 8;
    unrooted.max_paths = 8;
    let rooted = calls.forbidden_reachable(rooted);
    let unrooted = calls.forbidden_reachable(unrooted);
    let parts = vec![
        ("rooted", report_violations(ctx, "rooted", &rooted)),
        ("unrooted", report_violations(ctx, "unrooted", &unrooted)),
    ];
    report(ctx, "Calls", parts);
    Ok(())
}

#[polint::rule(id = "parity/ControlFlow", description = "ControlFlow parity", severity = "info")]
fn control_flow(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>) -> RuleResult {
    let mut guard = GuardQuery::new(EventPattern::call("writeBalance"), GuardPattern::call_any(["authorize"]));
    guard.max_paths = 8;
    let mut cleanup = LifecycleQuery::new(EventPattern::call("Begin"), EventPattern::call("Rollback"));
    cleanup.max_paths = 8;
    let missing = control.missing_guard(guard.clone());
    let outcomes = control.guard_outcomes(guard);
    let unclean = control.missing_cleanup(cleanup);
    let parts = vec![
        ("missing_guard", report_violations(ctx, "missing_guard", &missing)),
        ("guard_outcomes", report_results(ctx, "guard_outcomes", &outcomes)),
        ("missing_cleanup", report_violations(ctx, "missing_cleanup", &unclean)),
    ];
    report(ctx, "ControlFlow", parts);
    Ok(())
}

#[polint::rule(id = "parity/DataFlow", description = "DataFlow parity", severity = "info")]
fn data_flow(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let mut query = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::logger());
    query.barriers = BarrierPattern::call_any(["redact"]);
    query.minimum_precision = PolicyPrecision::Heuristic;
    query.max_paths = 8;
    let request = FlowSpec::new()
        .source(FlowSource::model("http_request"))
        .sink(FlowSink::model("log"));
    let named = FlowSpec::new()
        .source(FlowSource::named(["token"]))
        .sink(FlowSink::call("log.Println"));
    let forbidden = flow.forbidden(query);
    let request_answer = flow.flows(&request);
    let named_answer = flow.flows(&named);
    let parts = vec![
        ("forbidden", report_violations(ctx, "forbidden", &forbidden)),
        ("flows_request", report_flows(ctx, "request", &request_answer)),
        ("unknowns_request", digest(request_answer.unknowns.iter())),
        ("flows_named", report_flows(ctx, "named", &named_answer)),
        ("unknowns_named", digest(named_answer.unknowns.iter())),
    ];
    report(ctx, "DataFlow", parts);
    Ok(())
}

#[polint::rule(
    id = "parity/ChangedFiles",
    description = "ChangedFiles parity",
    severity = "info",
    kind = "review"
)]
fn changed_files(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let Some(first) = changes.iter().next() else {
        return Ok(());
    };
    let rendered: Vec<String> = changes
        .iter()
        .map(|change| {
            let copied: polint::sdk::facts::ChangedFileRef<'_> = change;
            assert_eq!(copied.source(), changes.source(copied.path()));
            format!(
                "{}|{:?}|{:?}|{}|{}|{}|{}|{}|{:?}",
                change.path(),
                change.status(),
                change.lines(),
                change.matches_glob("**/*.go"),
                change.is_added(),
                change.is_modified(),
                change.is_deleted(),
                change.is_renamed(),
                change.source(),
            )
        })
        .collect();
    // Anchored on a changed line so review diff-gating keeps it.
    let line = first.lines().first().map(|(start, _)| *start).unwrap_or(1).max(1);
    ctx.report(
        Diagnostic::info(ctx.rule_id(), first.path(), DiagnosticRange::point(line, 1), "ChangedFiles parity")
            .with_evidence("iter", digest(rendered))
            .with_evidence("is_empty", changes.is_empty().to_string())
            .with_evidence("contains_path", changes.contains_path(first.path()).to_string())
            .with_evidence("matches_glob", changes.matches_glob("**/*.ts").to_string())
            .with_evidence("lines_for", format!("{:?}", changes.lines_for(first.path())))
            .with_evidence("source", format!("{:?}", changes.source(first.path())))
            .with_evidence("source_miss", format!("{:?}", changes.source("no/such/file.go"))),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![
        source_files(),
        packages(),
        functions(),
        file_metrics(),
        function_metrics(),
        complexity_metrics(),
        imports(),
        resolved_imports(),
        module_graph(),
        symbols(),
        references(),
        references_to_symbols(),
        branches(),
        go_tests(),
        go_type_decls(),
        ts_components(),
        ts_classes(),
        string_literals(),
        jsx_attributes(),
        coverage(),
        cfg(),
        test_suite_metrics(),
        call_graph(),
        go_types(),
        go_types_by_function(),
        routes(),
        routes_served_from(),
        optional_views(),
        events(),
        calls(),
        control_flow(),
        data_flow(),
        changed_files(),
    ])
}
"#;

/// Go source added to the matrix Go fixture for the parity run: net/http
/// routes, a generic instantiation, and an interface implementation, so the
/// Go type and route views have content to compare.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
const PARITY_GO_SERVER: &str = r#"package main

import (
	"log"
	"net/http"
)

type Store[T any] struct {
	items []T
}

func (s *Store[T]) Add(item T) {
	s.items = append(s.items, item)
}

type Handler interface {
	Serve()
}

type ledger struct {
	Owner string `json:"owner"`
}

func (ledger) Serve() {}

func payHandler(w http.ResponseWriter, r *http.Request) {
	token := r.URL.Query().Get("token")
	log.Println(token)
	writeBalance()
}

func healthHandler(w http.ResponseWriter, r *http.Request) {}

func serve() {
	mux := http.NewServeMux()
	mux.HandleFunc("POST /pay", payHandler)
	mux.HandleFunc("GET /health", healthHandler)
	var store Store[string]
	store.Add("item")
	var handler Handler = ledger{Owner: "matrix"}
	handler.Serve()
	mux.ServeHTTP(nil, nil)
}
"#;

/// Every view type that implements the hidden fact-view trait in
/// `src/sdk/facts.rs`, read from the source so a new view must join the
/// parity pack.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn sdk_fact_view_types() -> BTreeSet<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sdk/facts.rs");
    let source =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let mut views = BTreeSet::new();
    for line in source.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("impl_fact_view!(") {
            let name = rest.split([',', ')']).next().unwrap_or_default();
            views.insert(name.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("impl<'a> FactView<'a> for ") {
            let name = rest.split('<').next().unwrap_or_default().trim();
            // The macro body itself names its `$ty` parameter.
            if !name.starts_with('$') {
                views.insert(name.to_string());
            }
        }
    }
    assert!(
        views.len() >= 20,
        "parsed too few fact views from {}: {views:?}",
        path.display()
    );
    views
}

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn write_parity_workspace(root: &Path) {
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["**/*.go", "**/*.ts", "**/*.tsx"]
exclude = []

[languages.go]
include_tests = false

[rules]
paths = [".polint/rules"]
"#,
    );
    // The rule-pack manifest and its lock file change between the two runs;
    // keep them out of the changeset `polint review` reports.
    write_file(&root.join(".gitignore"), ".polint/rules/\n");
    let fixtures = repo_root().join(FIXTURES_REL);
    copy_dir(&fixtures.join("go"), &root.join("go"));
    copy_dir(&fixtures.join("typescript"), &root.join("ts"));
    write_file(&root.join("go/server.go"), PARITY_GO_SERVER);
    write_file(&root.join(".polint/rules/src/main.rs"), PARITY_RULES_RS);
}

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn write_parity_manifest(root: &Path, mode: &str, features: &str) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    let manifest = root.join(".polint/rules/Cargo.toml");
    // Each parity test builds its own host in the shared rules target
    // directory, so tests running at the same time never rebuild or replace
    // each other's binary.
    let suffix = rule_pack_suffix(&manifest);
    write_file(
        &manifest,
        &format!(
            r#"[package]
name = "polint-matrix-parity-{mode}-{suffix}"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}"{features} }}

[workspace]
"#
        ),
    );
}

/// The two ways a parity rule pack links polint: the thin SDK, and the
/// embedded engine. Each entry is a mode name and its `polint` dependency
/// options.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
const PARITY_MODES: [(&str, &str); 2] = [
    ("thin", r#", default-features = false, features = ["sdk"]"#),
    ("embedded", ""),
];

/// The ids of the `check` rules in the parity pack.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn parity_check_rules() -> Vec<&'static str> {
    let rules: Vec<&str> = PARITY_RULES_RS
        .lines()
        .filter_map(|line| line.trim().strip_prefix("#[polint::rule(id = \""))
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert!(rules.len() >= 30, "parsed parity rules: {rules:?}");
    rules
}

/// `check` arguments for a parity run, optionally limited to one rule, with
/// the analysis cache on or off.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn parity_check_args(only: Option<&str>, cache: bool) -> Vec<&str> {
    let mut args = vec!["check", "--format", "json", "--fail-on", "none"];
    if !cache {
        args.push("--no-cache");
    }
    if let Some(rule) = only {
        args.extend(["--only-rule", rule]);
    }
    args
}

/// One message per run label whose thin output differs from the embedded
/// output.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn parity_mismatches(
    thin: &BTreeMap<String, String>,
    embedded: &BTreeMap<String, String>,
) -> Vec<String> {
    embedded
        .iter()
        .filter(|(label, output)| thin.get(*label) != Some(*output))
        .map(|(label, output)| {
            format!(
                "`{label}` differs\n{}",
                report_difference(thin.get(label).map_or("", String::as_str), output)
            )
        })
        .collect()
}

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn stdout_text(assert: assert_cmd::assert::Assert) -> String {
    String::from_utf8(assert.get_output().stdout.clone())
        .expect("polint stdout should be valid UTF-8")
}

/// Diagnostics present in one report and not the other, for a readable
/// failure when two runs differ.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn report_difference(left: &str, right: &str) -> String {
    labelled_report_difference(("thin", left), ("embedded", right))
}

/// Diagnostics present in one named report and not the other.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn labelled_report_difference(
    (left_label, left): (&str, &str),
    (right_label, right): (&str, &str),
) -> String {
    let parse = |text: &str| -> Vec<serde_json::Value> {
        serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|value| value["diagnostics"].as_array().cloned())
            .unwrap_or_default()
    };
    let (left, right) = (parse(left), parse(right));
    let only = |from: &[serde_json::Value], other: &[serde_json::Value]| {
        from.iter()
            .filter(|diagnostic| !other.contains(diagnostic))
            .map(|diagnostic| diagnostic.to_string())
            .collect::<Vec<_>>()
    };
    format!(
        "{left_label} only: {:#?}\n{right_label} only: {:#?}",
        only(&left, &right),
        only(&right, &left)
    )
}

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
fn parity_evidence<'a>(
    report: &'a serde_json::Value,
    rule_id: &str,
    label: &str,
) -> Option<&'a str> {
    diagnostics_for_rule(report, rule_id)
        .into_iter()
        .filter(|diagnostic| {
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.ends_with(" parity"))
        })
        .flat_map(|diagnostic| diagnostic["evidence"].as_array().into_iter().flatten())
        .find(|item| item["label"] == label)
        .and_then(|item| item["value"].as_str())
}

/// A thin-SDK rule pack reads every public fact view from the engine's
/// snapshot (and its policy queries over the engine connection) and must see
/// exactly what the same pack sees linked against the embedded engine. Each
/// rule also runs alone, so the snapshot carries only the sections that one
/// rule's views request: a section a view needs but does not request shows up
/// as a different count or digest.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
#[test]
fn capability_matrix_thin_sdk_views_match_embedded_engine() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_parity_workspace(root);

    let git = review_git_available();
    let mut base = String::new();
    if git {
        review_git_init_identity(root);
        base = review_git_commit_all(root, "base");
        let main_go = root.join("go/main.go");
        let main_source = fs::read_to_string(&main_go).unwrap();
        write_file(
            &main_go,
            &main_source.replace("func Rollback() {}", "func Rollback() {\n\t_ = 1\n}"),
        );
        write_file(
            &root.join("ts/util.ts"),
            "export function helper(label: string): string {\n  return label.trim();\n}\n",
        );
        review_git_commit_all(root, "change");
    } else {
        eprintln!("skipping the ChangedFiles parity run; git not on PATH");
    }

    let check_rules = parity_check_rules();

    let run = |args: &[&str]| -> String {
        stdout_text(polint_cmd().current_dir(root).args(args).assert().success())
    };

    let mut outputs: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    for (mode, features) in PARITY_MODES {
        write_parity_manifest(root, mode, features);
        let runs = outputs.entry(mode).or_default();
        runs.insert(
            "inspect rule".to_string(),
            run(&["inspect", "rule", "--format", "json"]),
        );
        runs.insert("check".to_string(), run(&parity_check_args(None, false)));
        for rule in &check_rules {
            runs.insert(
                format!("check --only-rule {rule}"),
                run(&parity_check_args(Some(rule), false)),
            );
        }
        if git {
            runs.insert(
                "review".to_string(),
                run(&[
                    "review",
                    &base,
                    "--format",
                    "json",
                    "--fail-on",
                    "none",
                    "--no-cache",
                    "--only-rule",
                    "parity/ChangedFiles",
                ]),
            );
        }
    }

    let thin = &outputs["thin"];
    let embedded = &outputs["embedded"];
    let mismatches = parity_mismatches(thin, embedded);
    assert!(
        mismatches.is_empty(),
        "thin SDK output differs from the embedded engine:\n{}",
        mismatches.join("\n\n")
    );

    // Every fact view the SDK can build is requested by some parity rule.
    let inspect: serde_json::Value = serde_json::from_str(&embedded["inspect rule"]).unwrap();
    let inspect_text = inspect.to_string();
    let uncovered: Vec<String> = sdk_fact_view_types()
        .into_iter()
        .filter(|view| !inspect_text.contains(&format!("\"view_type\":\"{view}\"")))
        .collect();
    assert!(
        uncovered.is_empty(),
        "fact views no parity rule requests: {uncovered:?}\n{inspect:#}"
    );

    // The comparison only means something where the views have content.
    let report: serde_json::Value = serde_json::from_str(&embedded["check"]).unwrap();
    let non_empty = |rule: &str, label: &str| {
        let value = parity_evidence(&report, rule, label)
            .unwrap_or_else(|| panic!("{rule} reported no `{label}` evidence: {report:#}"));
        let count: usize = value.split(':').next().unwrap().parse().unwrap();
        assert!(count > 0, "{rule} `{label}` is empty: {report:#}");
    };
    for (rule, label) in PARITY_NON_EMPTY {
        non_empty(rule, label);
    }
    for reserved in [
        "parity/Cfg",
        "parity/CoverageFacts",
        "parity/TestSuiteMetrics",
    ] {
        let blocked = diagnostics_for_rule(&report, "polint/capability")
            .into_iter()
            .any(|diagnostic| diagnostic_has_evidence(diagnostic, "rule", reserved));
        assert!(
            blocked,
            "{reserved} must be blocked by a capability diagnostic: {report:#}"
        );
    }
    if git {
        let review: serde_json::Value = serde_json::from_str(&embedded["review"]).unwrap();
        let value = parity_evidence(&review, "parity/ChangedFiles", "iter")
            .unwrap_or_else(|| panic!("ChangedFiles reported nothing: {review:#}"));
        assert!(
            !value.starts_with("0:"),
            "ChangedFiles is empty: {review:#}"
        );
    }
}

/// The parity holds with the analysis cache on, as users run polint. A warm
/// run rebuilds the fact database from the cached layers rather than from a
/// fresh analysis, and a store that is empty or not yet filled when the
/// engine writes the snapshot drops that section for thin hosts only. Each
/// mode runs cold, warm, and after an edit that changes Go and TypeScript
/// facts; every cached run must equal an uncached run of the same sources,
/// and the thin pack must equal the embedded pack on each. The warm run also
/// runs each rule alone, so one rule's sections cannot hide another's gaps.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
#[test]
fn capability_matrix_thin_sdk_views_match_embedded_engine_warm_and_after_edit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = &temp.path().join("repo");
    write_parity_workspace(root);
    let check_rules = parity_check_rules();

    let main_go = root.join("go/main.go");
    let app_ts = root.join("ts/app.ts");
    let original_go = fs::read_to_string(&main_go).unwrap();
    let original_ts = fs::read_to_string(&app_ts).unwrap();
    // The edits add a guard and a cleanup call, a call graph edge, and a new
    // function in each language.
    let edited_go = original_go
        .replace(
            "func handler(token string) {\n\tdangerous()",
            "func handler(token string) {\n\tauthorize()\n\tdangerous()",
        )
        .replace("\t_ = tx\n", "\tdefer Rollback()\n\t_ = tx\n")
        + "\nfunc audit() {\n\tRollback()\n}\n";
    let edited_ts = original_ts.replace(
        "  dangerous();\n  writeBalance();",
        "  authorize();\n  dangerous();\n  writeBalance();\n  Rollback();",
    ) + "\nexport function audit(): void {\n  Rollback();\n}\n";
    assert_ne!(edited_go, original_go, "the Go edit must apply");
    assert_ne!(edited_ts, original_ts, "the TypeScript edit must apply");

    let mut outputs: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    let mut cache_mismatches = Vec::new();
    for (mode, features) in PARITY_MODES {
        write_file(&main_go, &original_go);
        write_file(&app_ts, &original_ts);
        write_parity_manifest(root, mode, features);
        let cache_dir = temp.path().join(format!("cache-{mode}"));
        let run = |args: &[&str]| -> String {
            stdout_text(
                polint_cmd()
                    .current_dir(root)
                    .env("POLINT_CACHE_DIR", &cache_dir)
                    .args(args)
                    .assert()
                    .success(),
            )
        };
        let runs = outputs.entry(mode).or_default();

        let cold = run(&parity_check_args(None, true));
        let analysis_cache = cache_dir.join("analysis");
        let cached_entries = fs::read_dir(&analysis_cache)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert!(
            cached_entries > 0,
            "{mode}: the cold run wrote no analysis cache to {}",
            analysis_cache.display()
        );
        let warm = run(&parity_check_args(None, true));
        for rule in &check_rules {
            runs.insert(
                format!("warm check --only-rule {rule}"),
                run(&parity_check_args(Some(rule), true)),
            );
        }
        let uncached = run(&parity_check_args(None, false));

        write_file(&main_go, &edited_go);
        write_file(&app_ts, &edited_ts);
        let after_edit = run(&parity_check_args(None, true));
        let uncached_edited = run(&parity_check_args(None, false));
        assert_ne!(
            uncached, uncached_edited,
            "{mode}: the edits must change the reported facts"
        );

        for (label, cached, expected) in [
            ("cold", &cold, &uncached),
            ("warm", &warm, &uncached),
            ("after edit", &after_edit, &uncached_edited),
        ] {
            if cached != expected {
                cache_mismatches.push(format!(
                    "{mode} `{label}` check differs from --no-cache\n{}",
                    labelled_report_difference(("cached", cached), ("uncached", expected))
                ));
            }
        }
        runs.insert("cold check".to_string(), cold);
        runs.insert("warm check".to_string(), warm);
        runs.insert("after edit check".to_string(), after_edit);
        runs.insert("uncached edited check".to_string(), uncached_edited);
    }
    let thin = &outputs["thin"];
    let embedded = &outputs["embedded"];
    let mismatches = parity_mismatches(thin, embedded);
    assert!(
        cache_mismatches.is_empty() && mismatches.is_empty(),
        "cached output differs from uncached output:\n{}\n\n\
         thin SDK output differs from the embedded engine with the cache on:\n{}",
        cache_mismatches.join("\n\n"),
        mismatches.join("\n\n")
    );

    // The edits reach the views the comparison is about.
    let before: serde_json::Value = serde_json::from_str(&embedded["warm check"]).unwrap();
    let after: serde_json::Value = serde_json::from_str(&embedded["after edit check"]).unwrap();
    for (rule, label) in [
        ("parity/Functions", "for_file"),
        ("parity/CallGraph", "edges"),
        ("parity/Symbols", "all"),
        ("parity/ControlFlow", "missing_guard"),
    ] {
        let value = |report| {
            parity_evidence(report, rule, label)
                .unwrap_or_else(|| panic!("{rule} reported no `{label}` evidence"))
                .to_string()
        };
        assert_ne!(
            value(&before),
            value(&after),
            "{rule} `{label}` did not change after the edit"
        );
    }
}

/// `(rule, evidence)` pairs the parity fixture populates, so the parity check
/// cannot pass by comparing two empty answers.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
const PARITY_NON_EMPTY: &[(&str, &str)] = &[
    ("parity/SourceFiles", "all"),
    ("parity/Packages", "all"),
    ("parity/Functions", "for_file"),
    ("parity/FileMetrics", "get"),
    ("parity/FunctionMetrics", "for_file"),
    ("parity/ComplexityMetrics", "for_file"),
    ("parity/Imports", "edges"),
    ("parity/ResolvedImports", "for_import"),
    ("parity/ModuleGraphFacts", "edges_from_file"),
    ("parity/Symbols", "stable_key"),
    ("parity/Symbols", "definitions"),
    ("parity/References", "stable_key"),
    ("parity/ReferencesToSymbols", "to_any"),
    ("parity/BranchObligations", "for_function"),
    ("parity/GoTests", "related_for_file"),
    ("parity/GoTypeDecls", "for_file"),
    ("parity/TsComponents", "for_file"),
    ("parity/TsClasses", "for_file"),
    ("parity/StringLiterals", "for_file"),
    ("parity/JsxAttributes", "for_file"),
    ("parity/CallGraph", "callees"),
    ("parity/GoTypes", "fields_of"),
    ("parity/GoTypes", "instantiations_of"),
    ("parity/GoTypes", "implementers"),
    ("parity/GoTypesByFunction", "parameters"),
    ("parity/Routes", "handled_by"),
    ("parity/RoutesServedFrom", "served_from"),
    ("parity/OptionalViews", "call_graph"),
    ("parity/OptionalViews", "go_types"),
    ("parity/OptionalViews", "routes"),
    ("parity/Events", "dangerous"),
    ("parity/Calls", "rooted"),
    ("parity/ControlFlow", "missing_guard"),
    ("parity/ControlFlow", "missing_cleanup"),
    ("parity/DataFlow", "forbidden"),
    ("parity/DataFlow", "flows_request"),
];

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
const DEMAND_PACK_RULES_RS: &str = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "demand/source-only",
    description = "Inspect source files without syntax parsers",
    severity = "info"
)]
fn demand_source_only(ctx: &mut RuleCtx<'_>, files: SourceFiles<'_>) -> RuleResult {
    let mut paths: Vec<&str> = files.iter().map(|file| file.relative_path.as_str()).collect();
    paths.sort();
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            format!("source count: {}", paths.len()),
        )
        .with_evidence("paths", paths.join(",")),
    );
    Ok(())
}

#[polint::rule(
    id = "demand/review-source",
    description = "Inspect source and changed files in review",
    severity = "info",
    kind = "review"
)]
fn demand_review_source(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    changes: ChangedFiles<'_>,
) -> RuleResult {
    let Some(first) = changes.iter().next() else {
        return Ok(());
    };
    let line = first.lines().first().map(|(start, _)| *start).unwrap_or(1).max(1);
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            first.path(),
            DiagnosticRange::point(line, 1),
            "review source probe",
        )
        .with_evidence("source_count", files.iter().count().to_string())
        .with_evidence("changed_count", changes.iter().count().to_string()),
    );
    Ok(())
}

#[polint::rule(
    id = "demand/review-changed-only",
    description = "Inspect changed files only in review",
    severity = "info",
    kind = "review"
)]
fn demand_review_changed_only(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let Some(first) = changes.iter().next() else {
        return Ok(());
    };
    assert_eq!(first.source(), changes.source(first.path()));
    let line = first.lines().first().map(|(start, _)| *start).unwrap_or(1).max(1);
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            first.path(),
            DiagnosticRange::point(line, 1),
            "review changed probe",
        )
        .with_evidence("changed_count", changes.iter().count().to_string())
        .with_evidence("source_len", first.source().map(|s| s.len()).unwrap_or(usize::MAX).to_string()),
    );
    Ok(())
}

#[polint::rule(
    id = "demand/go-only",
    description = "Inspect Go packages and type declarations",
    severity = "info"
)]
fn demand_go_only(
    ctx: &mut RuleCtx<'_>,
    packages: Packages<'_>,
    decls: GoTypeDecls<'_>,
) -> RuleResult {
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "go syntax probe",
        )
        .with_evidence("packages", packages.iter().count().to_string())
        .with_evidence("go_type_decls", decls.iter().count().to_string()),
    );
    Ok(())
}

#[polint::rule(
    id = "demand/ts-only",
    description = "Inspect TS classes and components",
    severity = "info"
)]
fn demand_ts_only(
    ctx: &mut RuleCtx<'_>,
    classes: TsClasses<'_>,
    components: TsComponents<'_>,
) -> RuleResult {
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "ts syntax probe",
        )
        .with_evidence("ts_classes", classes.iter().count().to_string())
        .with_evidence("ts_components", components.iter().count().to_string()),
    );
    Ok(())
}

#[polint::rule(
    id = "demand/combined",
    description = "Combine source, imports, and file metrics",
    severity = "info"
)]
fn demand_combined(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    imports: Imports<'_>,
    metrics: FileMetrics<'_>,
) -> RuleResult {
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "combined probe",
        )
        .with_evidence("files", files.iter().count().to_string())
        .with_evidence("imports", imports.iter().count().to_string())
        .with_evidence("metrics", metrics.iter().count().to_string()),
    );
    Ok(())
}

#[polint::rule(
    id = "demand/blocked-hard",
    description = "Request an unsupported hard capability alongside calls",
    severity = "info"
)]
fn demand_blocked_hard(ctx: &mut RuleCtx<'_>, _cfg: Cfg<'_>, _calls: Calls<'_>) -> RuleResult {
    ctx.report(Diagnostic::info(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        "must never execute",
    ));
    Ok(())
}

#[polint::rule(
    id = "demand/go-types",
    description = "Request Go semantic types",
    severity = "info"
)]
fn demand_go_types(ctx: &mut RuleCtx<'_>, types: GoTypes<'_>) -> RuleResult {
    ctx.report(
        Diagnostic::info(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "go types probe",
        )
        .with_evidence("fields", types.fields().count().to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![
        demand_source_only(),
        demand_review_source(),
        demand_review_changed_only(),
        demand_go_only(),
        demand_ts_only(),
        demand_combined(),
        demand_blocked_hard(),
        demand_go_types(),
    ])
}
"#;

/// Verifies view-exact provider scheduling through a generated external rule
/// pack in both thin-SDK and embedded modes: source-only and review rules write
/// zero syntax cache entries and emit no unrelated parser diagnostics; Go-only
/// and TS-only views run only their own language parser; blocked hard
/// capabilities neither execute nor pull deep providers; missing Go setup
/// preserves capability diagnostics; forced validation and empty workspaces
/// match identically across both execution modes.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
#[test]
fn demand_scheduled_external_pack_thin_and_embedded_parity_and_cache_isolation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("repo");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["**/*.go", "**/*.ts", "**/*.tsx"]
exclude = []

[rules]
paths = [".polint/rules"]

[profiles.source_and_blocked]
rules = ["demand/source-only", "demand/blocked-hard"]

[profiles.empty_scope]
rules = ["demand/source-only"]
"#,
    );
    write_file(&root.join(".gitignore"), ".polint/rules/\n");
    write_file(
        &root.join("src/good.go"),
        "package demo\n\nimport \"fmt\"\n\ntype Widget struct{ Name string }\n\nfunc Run() {\n\tfmt.Println(\"ok\")\n}\n",
    );
    write_file(
        &root.join("src/broken.go"),
        "package demo\nfunc broken( {\n",
    );
    write_file(
        &root.join("src/good.tsx"),
        "import './other';\nexport class Box {}\nexport function Card() { return <div data-id=\"1\" />; }\n",
    );
    write_file(&root.join("src/broken.ts"), "export function broken( {\n");
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        DEMAND_PACK_RULES_RS,
    );

    let git = review_git_available();
    let mut base = String::new();
    if git {
        review_git_init_identity(&root);
        base = review_git_commit_all(&root, "base");
        write_file(
            &root.join("src/good.go"),
            "package demo\n\nimport \"fmt\"\n\ntype Widget struct{ Name string }\n\nfunc Run() {\n\tfmt.Println(\"changed\")\n}\n",
        );
        review_git_commit_all(&root, "change");
    }

    let empty_root = temp.path().join("empty-repo");
    write_file(
        &empty_root.join(".polint.toml"),
        r#"
[workspace]
include = ["**/*.go", "**/*.ts", "**/*.tsx"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &empty_root.join(".polint/rules/src/main.rs"),
        DEMAND_PACK_RULES_RS,
    );

    let mut outputs: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    for (mode, features) in PARITY_MODES {
        write_parity_manifest(&root, mode, features);
        write_parity_manifest(&empty_root, mode, features);
        let runs = outputs.entry(mode).or_default();

        let analysis_non_timing_records = |cache_dir: &Path| -> Vec<String> {
            fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
                let Ok(entries) = fs::read_dir(dir) else {
                    return;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        collect(root, &path, out);
                    } else if path.is_file() {
                        let is_rule_timings = fs::read_to_string(&path)
                            .map(|body| body.contains("\"rule-timings-v1\""))
                            .unwrap_or(false);
                        if !is_rule_timings {
                            let rel = path
                                .strip_prefix(root)
                                .unwrap_or(&path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            out.push(rel);
                        }
                    }
                }
            }
            let analysis = cache_dir.join("analysis");
            let mut out = Vec::new();
            collect(&analysis, &analysis, &mut out);
            out.sort();
            out
        };

        let run_with_cache = |dir: &Path,
                              label: &str,
                              args: &[&str],
                              validate_facts: bool|
         -> (String, Vec<String>) {
            let cache_dir = temp.path().join(format!("cache-{mode}-{label}"));
            let mut cmd = polint_cmd();
            cmd.current_dir(dir)
                .env("POLINT_CACHE_DIR", &cache_dir)
                .args(args);
            if validate_facts {
                cmd.env("POLINT_VALIDATE_FACTS", "1");
            }
            let out = stdout_text(cmd.assert().success());
            let records = analysis_non_timing_records(&cache_dir);
            (out, records)
        };

        let (source_out, source_cache) = run_with_cache(
            &root,
            "source",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/source-only",
            ],
            false,
        );
        assert!(
            source_cache.is_empty(),
            "{mode}: source-only check must write zero syntax/layer cache records, found: {source_cache:?}"
        );
        let source_json: serde_json::Value = serde_json::from_str(&source_out).unwrap();
        assert_eq!(
            diagnostics_for_rule(&source_json, "demand/source-only").len(),
            1
        );
        assert!(diagnostics_for_rule(&source_json, "parser/go").is_empty());
        assert!(diagnostics_for_rule(&source_json, "parser/ts").is_empty());

        let (source_validated, _) = run_with_cache(
            &root,
            "source-validated",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/source-only",
            ],
            true,
        );
        assert_eq!(
            source_validated, source_out,
            "{mode}: forced validation must match normal source-only JSON output"
        );

        let (blocked_out, blocked_cache) = run_with_cache(
            &root,
            "source-and-blocked",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--profile",
                "source_and_blocked",
            ],
            false,
        );
        assert!(
            blocked_cache.is_empty(),
            "{mode}: unsupported hard sibling must not write syntax/layer cache records, found: {blocked_cache:?}"
        );
        let blocked_json: serde_json::Value = serde_json::from_str(&blocked_out).unwrap();
        assert_eq!(
            diagnostics_for_rule(&blocked_json, "demand/source-only").len(),
            1
        );
        assert!(diagnostics_for_rule(&blocked_json, "demand/blocked-hard").is_empty());
        assert!(
            diagnostics_for_rule(&blocked_json, "polint/capability")
                .into_iter()
                .any(|diag| diagnostic_has_evidence(diag, "rule", "demand/blocked-hard"))
        );
        assert!(diagnostics_for_rule(&blocked_json, "parser/go").is_empty());
        assert!(diagnostics_for_rule(&blocked_json, "parser/ts").is_empty());

        let (go_out, go_cache) = run_with_cache(
            &root,
            "go-only",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/go-only",
            ],
            false,
        );
        assert!(
            !go_cache.is_empty(),
            "{mode}: go-only check should populate Go syntax cache records"
        );
        let go_json: serde_json::Value = serde_json::from_str(&go_out).unwrap();
        assert_eq!(diagnostics_for_rule(&go_json, "demand/go-only").len(), 1);
        assert!(!diagnostics_for_rule(&go_json, "parser/go").is_empty());
        assert!(diagnostics_for_rule(&go_json, "parser/ts").is_empty());

        let (ts_out, ts_cache) = run_with_cache(
            &root,
            "ts-only",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/ts-only",
            ],
            false,
        );
        assert!(
            !ts_cache.is_empty(),
            "{mode}: ts-only check should populate TS syntax cache records"
        );
        let ts_json: serde_json::Value = serde_json::from_str(&ts_out).unwrap();
        assert_eq!(diagnostics_for_rule(&ts_json, "demand/ts-only").len(), 1);
        assert!(diagnostics_for_rule(&ts_json, "parser/go").is_empty());
        assert!(!diagnostics_for_rule(&ts_json, "parser/ts").is_empty());

        let (combined_out, _) = run_with_cache(
            &root,
            "combined",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/combined",
            ],
            false,
        );
        let combined_json: serde_json::Value = serde_json::from_str(&combined_out).unwrap();
        assert_eq!(
            diagnostics_for_rule(&combined_json, "demand/combined").len(),
            1
        );
        assert!(!diagnostics_for_rule(&combined_json, "parser/go").is_empty());
        assert!(!diagnostics_for_rule(&combined_json, "parser/ts").is_empty());

        let (combined_validated, _) = run_with_cache(
            &root,
            "combined-validated",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/combined",
            ],
            true,
        );
        assert_eq!(
            combined_validated, combined_out,
            "{mode}: forced validation must match normal combined JSON output"
        );

        let (missing_setup_out, _) = run_with_cache(
            &root,
            "go-types-missing-setup",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/go-types",
            ],
            false,
        );
        let missing_setup_json: serde_json::Value =
            serde_json::from_str(&missing_setup_out).unwrap();
        assert!(diagnostics_for_rule(&missing_setup_json, "demand/go-types").is_empty());
        assert!(
            diagnostics_for_rule(&missing_setup_json, "polint/capability")
                .into_iter()
                .any(|diag| diagnostic_has_evidence(diag, "rule", "demand/go-types")),
            "{mode}: missing go.mod setup must produce polint/capability diagnostic: {missing_setup_json:#}"
        );

        let (empty_out, empty_cache) = run_with_cache(
            &empty_root,
            "empty-workspace",
            &[
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "demand/source-only",
            ],
            false,
        );
        assert!(
            empty_cache.is_empty(),
            "{mode}: empty workspace must write zero syntax/layer cache records, found: {empty_cache:?}"
        );

        runs.insert("source".to_string(), source_out);
        runs.insert("source-and-blocked".to_string(), blocked_out);
        runs.insert("go-only".to_string(), go_out);
        runs.insert("ts-only".to_string(), ts_out);
        runs.insert("combined".to_string(), combined_out);
        runs.insert("missing-setup".to_string(), missing_setup_out);
        runs.insert("empty-workspace".to_string(), empty_out);

        if git {
            for (label, rule) in [
                ("review-source", "demand/review-source"),
                ("review-changed-only", "demand/review-changed-only"),
            ] {
                let (review_out, review_cache) = run_with_cache(
                    &root,
                    label,
                    &[
                        "review",
                        &base,
                        "--format",
                        "json",
                        "--fail-on",
                        "none",
                        "--only-rule",
                        rule,
                    ],
                    false,
                );
                assert!(
                    review_cache.is_empty(),
                    "{mode}: {label} must write zero syntax/layer cache records, found: {review_cache:?}"
                );
                let review_json: serde_json::Value = serde_json::from_str(&review_out).unwrap();
                assert_eq!(diagnostics_for_rule(&review_json, rule).len(), 1);
                assert!(diagnostics_for_rule(&review_json, "parser/go").is_empty());
                assert!(diagnostics_for_rule(&review_json, "parser/ts").is_empty());
                runs.insert(label.to_string(), review_out);
            }
        }
    }

    let mismatches = parity_mismatches(&outputs["thin"], &outputs["embedded"]);
    assert!(
        mismatches.is_empty(),
        "thin and embedded demand-scheduled outputs diverged:\n{}",
        mismatches.join("\n\n")
    );
}

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
const SYNTAX_RESTORE_PACK_RULES_RS: &str = r#"use std::process::ExitCode;
use polint::sdk::prelude::*;

fn emit(ctx: &mut RuleCtx<'_>, summary: &str, details: Vec<(&str, String)>) {
    let mut diag = Diagnostic::info(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        summary,
    );
    for (label, value) in details {
        diag = diag.with_evidence(label, value);
    }
    ctx.report(diag);
}

#[polint::rule(id = "restore/imports", description = "Check imports and IDs", severity = "info")]
fn restore_imports(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    let first_pass: Vec<String> = imports
        .iter()
        .map(|imp| format!("{}:{}", imp.id.raw(), imp.path))
        .collect();
    let second_pass: Vec<String> = imports
        .iter()
        .map(|imp| format!("{}:{}", imp.id.raw(), imp.path))
        .collect();
    assert_eq!(first_pass, second_pass);
    emit(
        ctx,
        "imports",
        vec![
            ("count", first_pass.len().to_string()),
            ("first", first_pass.first().cloned().unwrap_or_default()),
            ("last", first_pass.last().cloned().unwrap_or_default()),
        ],
    );
    Ok(())
}

#[polint::rule(id = "restore/metrics", description = "Check metrics and function IDs", severity = "info")]
fn restore_metrics(
    ctx: &mut RuleCtx<'_>,
    file_metrics: FileMetrics<'_>,
    fn_metrics: FunctionMetrics<'_>,
    complexity: ComplexityMetrics<'_>,
) -> RuleResult {
    let fn_ids: Vec<u64> = fn_metrics.iter().map(|m| m.function.raw()).collect();
    let cx_ids: Vec<u64> = complexity.iter().map(|m| m.function.raw()).collect();
    assert_eq!(fn_ids, cx_ids);
    let lookup_hits = fn_metrics
        .iter()
        .filter(|m| fn_metrics.get(m.function).is_some() && complexity.get(m.function).is_some())
        .count();
    emit(
        ctx,
        "metrics",
        vec![
            ("files", file_metrics.iter().count().to_string()),
            ("functions", fn_ids.len().to_string()),
            ("lookup_hits", lookup_hits.to_string()),
            ("first_fn", fn_ids.first().copied().unwrap_or(u64::MAX).to_string()),
            ("last_fn", fn_ids.last().copied().unwrap_or(u64::MAX).to_string()),
        ],
    );
    Ok(())
}

#[polint::rule(id = "restore/go-tests", description = "Check Go tests and function joins", severity = "info")]
fn restore_go_tests(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    tests: GoTests<'_>,
) -> RuleResult {
    let linked: Vec<String> = tests
        .iter()
        .map(|t| {
            format!(
                "{}:{}",
                t.name,
                t.function.map(|id| id.raw().to_string()).unwrap_or_else(|| "none".to_string())
            )
        })
        .collect();
    let related_hits = files
        .iter()
        .filter(|f| !tests.related_for_file(f.id).is_empty())
        .count();
    emit(
        ctx,
        "go-tests",
        vec![
            ("count", linked.len().to_string()),
            ("linked", linked.join(",")),
            ("related_hits", related_hits.to_string()),
        ],
    );
    Ok(())
}

#[polint::rule(id = "restore/branches", description = "Check branch obligations and function joins", severity = "info")]
fn restore_branches(ctx: &mut RuleCtx<'_>, branches: BranchObligations<'_>) -> RuleResult {
    let with_fn = branches.iter().filter(|b| b.function.is_some()).count();
    let first = branches
        .iter()
        .next()
        .map(|b| {
            format!(
                "{}:{}",
                b.id.raw(),
                b.function.map(|id| id.raw().to_string()).unwrap_or_else(|| "none".to_string())
            )
        })
        .unwrap_or_default();
    emit(
        ctx,
        "branches",
        vec![
            ("count", branches.iter().count().to_string()),
            ("with_fn", with_fn.to_string()),
            ("first", first),
        ],
    );
    Ok(())
}

#[polint::rule(id = "restore/go-types", description = "Check Go structural types", severity = "info")]
fn restore_go_types(ctx: &mut RuleCtx<'_>, decls: GoTypeDecls<'_>) -> RuleResult {
    emit(
        ctx,
        "go-types",
        vec![("count", decls.iter().count().to_string())],
    );
    Ok(())
}

#[polint::rule(id = "restore/ts-components", description = "Check TS components and function joins", severity = "info")]
fn restore_ts_components(ctx: &mut RuleCtx<'_>, components: TsComponents<'_>) -> RuleResult {
    let with_fn = components.iter().filter(|c| c.function.is_some()).count();
    let first = components
        .iter()
        .next()
        .map(|c| {
            format!(
                "{}:{}",
                c.name,
                c.function.map(|id| id.raw().to_string()).unwrap_or_else(|| "none".to_string())
            )
        })
        .unwrap_or_default();
    emit(
        ctx,
        "ts-components",
        vec![
            ("count", components.iter().count().to_string()),
            ("with_fn", with_fn.to_string()),
            ("first", first),
        ],
    );
    Ok(())
}

#[polint::rule(id = "restore/literals", description = "Check string literals", severity = "info")]
fn restore_literals(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    emit(
        ctx,
        "literals",
        vec![("count", literals.iter().count().to_string())],
    );
    Ok(())
}

#[polint::rule(id = "restore/broad", description = "Inspect every syntax and metric view", severity = "info")]
#[expect(clippy::too_many_arguments, reason = "broad probe intentionally exercises every syntax view")]
fn restore_broad(
    ctx: &mut RuleCtx<'_>,
    packages: Packages<'_>,
    functions: Functions<'_>,
    imports: Imports<'_>,
    branches: BranchObligations<'_>,
    tests: GoTests<'_>,
    go_decls: GoTypeDecls<'_>,
    ts_components: TsComponents<'_>,
    ts_classes: TsClasses<'_>,
    literals: StringLiterals<'_>,
    jsx: JsxAttributes<'_>,
    file_metrics: FileMetrics<'_>,
    fn_metrics: FunctionMetrics<'_>,
    complexity: ComplexityMetrics<'_>,
) -> RuleResult {
    emit(
        ctx,
        "broad",
        vec![
            ("packages", packages.iter().count().to_string()),
            ("functions", functions.iter().count().to_string()),
            ("imports", imports.iter().count().to_string()),
            ("branches", branches.iter().count().to_string()),
            ("tests", tests.iter().count().to_string()),
            ("go_decls", go_decls.iter().count().to_string()),
            ("ts_components", ts_components.iter().count().to_string()),
            ("ts_classes", ts_classes.iter().count().to_string()),
            ("literals", literals.iter().count().to_string()),
            ("jsx", jsx.iter().count().to_string()),
            ("file_metrics", file_metrics.iter().count().to_string()),
            ("fn_metrics", fn_metrics.iter().count().to_string()),
            ("complexity", complexity.iter().count().to_string()),
        ],
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![
        restore_imports(),
        restore_metrics(),
        restore_go_tests(),
        restore_branches(),
        restore_go_types(),
        restore_ts_components(),
        restore_literals(),
        restore_broad(),
    ])
}
"#;

/// Verifies narrow->broad and broad->narrow cache transitions across both thin
/// and embedded external `.polint/rules` packs on a 32-shard Go+TS repository
/// (exercising both local layer caches and, on Unix, the shared syntax cache).
///
/// Note: Debug test binaries enable fact-metadata validation (`cfg!(debug_assertions)`),
/// which conservatively forces `SyntaxRestoreMask::ALL`. Non-validation masked
/// execution (proving excluded stores hold 0 rows alongside embedded rule execution
/// and byte-identical thin-SDK PLSN snapshot output) is covered directly by
/// `analysis_kernel::tests::masked_syntax_restore_embedded_thin_snapshot_and_shared_cache_parity`
/// and `analysis_kernel::tests::syntax_restore_mask_cache_transitions_across_bucket_counts_and_fallbacks`.
#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
#[test]
fn syntax_restore_projection_narrow_broad_cache_and_host_parity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("repo");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["**/*.go", "**/*.ts", "**/*.tsx"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(&root.join(".gitignore"), ".polint/rules/\n");

    // Create enough Go and TS files to populate all 32 syntax shards, plus malformed
    // files to pin parser diagnostics across masked and full restores.
    for idx in 0..96 {
        write_file(
            &root.join(format!("go_pkg/file_{idx:03}.go")),
            &format!(
                "package gopkg\n\nimport \"fmt\"\n\ntype Widget{idx} struct {{ Name string }}\n\nfunc Run{idx}(n int) error {{\n\tif n > 0 {{ fmt.Println(\"go-{idx}\") }}\n\treturn nil\n}}\n"
            ),
        );
        write_file(
            &root.join(format!("web/comp_{idx:03}.tsx")),
            &format!(
                "import {{ dep }} from './dep-{idx}';\nexport class Box{idx} {{}}\nexport function Card{idx}() {{ return <div data-id=\"ts-{idx}\">{{dep}}</div>; }}\nexport function helper{idx}(n: number) {{ return n > 0 ? \"hi-{idx}\" : \"lo-{idx}\"; }}\n"
            ),
        );
    }
    write_file(
        &root.join("go_pkg/file_000_test.go"),
        "package gopkg\n\nimport \"testing\"\n\nfunc TestRun000(t *testing.T) {\n\tt.Run(\"case\", func(t *testing.T) { if Run000(1) != nil { t.Fatal(\"err\") } })\n}\n",
    );
    write_file(
        &root.join("go_pkg/broken.go"),
        "package gopkg\nfunc broken( {\n",
    );
    write_file(&root.join("web/broken.ts"), "export function broken( {\n");
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        SYNTAX_RESTORE_PACK_RULES_RS,
    );

    let narrow_rules = [
        "restore/imports",
        "restore/metrics",
        "restore/go-tests",
        "restore/branches",
        "restore/go-types",
        "restore/ts-components",
        "restore/literals",
    ];

    let mut outputs: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    for (mode, features) in PARITY_MODES {
        write_parity_manifest(&root, mode, features);
        let runs = outputs.entry(mode).or_default();

        let run_rule = |cache_dir: &Path, rule: &str, validate_facts: bool| -> String {
            let mut cmd = polint_cmd();
            cmd.current_dir(&root)
                .env("POLINT_CACHE_DIR", cache_dir)
                .args([
                    "check",
                    "--format",
                    "json",
                    "--fail-on",
                    "none",
                    "--only-rule",
                    rule,
                ]);
            if validate_facts {
                cmd.env("POLINT_VALIDATE_FACTS", "1");
            }
            stdout_text(cmd.assert().success())
        };

        // Sequence A: Narrow cold -> Narrow warm -> Broad warm (same cache).
        let cache_narrow_first = temp.path().join(format!("cache-narrow-first-{mode}"));
        let narrow_cold = run_rule(&cache_narrow_first, "restore/imports", false);
        let narrow_warm = run_rule(&cache_narrow_first, "restore/imports", false);
        assert_eq!(
            narrow_warm, narrow_cold,
            "{mode}: narrow warm must match narrow cold"
        );
        let broad_after_narrow = run_rule(&cache_narrow_first, "restore/broad", false);

        // Fresh uncached broad reference (using isolated cache dir + validation).
        let cache_broad_validated = temp.path().join(format!("cache-broad-validated-{mode}"));
        let broad_validated = run_rule(&cache_broad_validated, "restore/broad", true);
        assert_eq!(
            broad_after_narrow, broad_validated,
            "{mode}: broad warm after narrow cold must match validated full broad output"
        );
        let broad_json: serde_json::Value = serde_json::from_str(&broad_after_narrow).unwrap();
        assert_eq!(diagnostics_for_rule(&broad_json, "restore/broad").len(), 1);
        assert!(!diagnostics_for_rule(&broad_json, "parser/go").is_empty());
        assert!(!diagnostics_for_rule(&broad_json, "parser/ts").is_empty());
        runs.insert("broad-after-narrow".to_string(), broad_after_narrow);

        // Sequence B: Broad cold -> Narrow warm for every narrow view, compared against
        // validated runs (full restore).
        let cache_broad_first = temp.path().join(format!("cache-broad-first-{mode}"));
        let broad_cold = run_rule(&cache_broad_first, "restore/broad", false);
        assert_eq!(broad_cold, broad_validated);

        for rule in narrow_rules {
            let warm_out = run_rule(&cache_broad_first, rule, false);
            let validated_cache = temp
                .path()
                .join(format!("cache-validated-{mode}-{}", rule.replace('/', "_")));
            let validated_out = run_rule(&validated_cache, rule, true);
            assert_eq!(
                warm_out, validated_out,
                "{mode}: warm narrow {rule} after broad cold must match validated full output"
            );
            let parsed: serde_json::Value = serde_json::from_str(&warm_out).unwrap();
            assert_eq!(
                diagnostics_for_rule(&parsed, rule).len(),
                1,
                "{mode}: expected 1 finding for {rule}"
            );
            runs.insert(rule.to_string(), warm_out);
        }

        // Sequence C (Unix): real on-disk SharedSyntax cache (git repo, POLINT_CACHE_DIR
        // unset, isolated HOME/XDG_CACHE_HOME) across narrow-cold -> broad-warm -> narrow-warm.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            const AMBIENT_GIT_ENVS: &[&str] = &[
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                "GIT_OBJECT_DIRECTORY",
            ];

            if !root.join(".git").exists() {
                let mut init_cmd = StdCommand::new("git");
                init_cmd.arg("-C").arg(&root).arg("init");
                for name in AMBIENT_GIT_ENVS {
                    init_cmd.env_remove(name);
                }
                let init = init_cmd
                    .output()
                    .expect("git init for shared syntax parity");
                assert!(
                    init.status.success(),
                    "git init failed: {}",
                    String::from_utf8_lossy(&init.stderr)
                );
            }
            let shared_home = temp.path().join(format!("shared-home-{mode}"));
            let shared_xdg = shared_home.join("cache");
            let shared_macos_caches = shared_home.join("Library/Caches");
            fs::create_dir_all(&shared_xdg).expect("create isolated XDG cache home");
            fs::create_dir_all(&shared_macos_caches).expect("create isolated macOS cache home");
            let shared_cache_root = if cfg!(target_os = "macos") {
                shared_macos_caches.join("polint/facts/v1")
            } else {
                shared_xdg.join("polint/facts/v1")
            };
            let parent_home = std::env::var_os("HOME").map(PathBuf::from);
            let cargo_home = std::env::var_os("CARGO_HOME")
                .map(PathBuf::from)
                .or_else(|| parent_home.as_ref().map(|home| home.join(".cargo")));
            let rustup_home = std::env::var_os("RUSTUP_HOME")
                .map(PathBuf::from)
                .or_else(|| parent_home.as_ref().map(|home| home.join(".rustup")));

            let build_shared_cmd = |format: &str, rule: &str| -> Command {
                let mut cmd = polint_cmd();
                if let Some(ref cargo_home) = cargo_home {
                    cmd.env("CARGO_HOME", cargo_home);
                }
                if let Some(ref rustup_home) = rustup_home {
                    cmd.env("RUSTUP_HOME", rustup_home);
                }
                cmd.current_dir(&root)
                    .env("HOME", &shared_home)
                    .env("XDG_CACHE_HOME", &shared_xdg)
                    .env_remove("POLINT_CACHE_DIR")
                    .env_remove("CI")
                    .env_remove("GITHUB_ACTIONS")
                    .env_remove("POLINT_FACT_CACHE");
                for name in AMBIENT_GIT_ENVS {
                    cmd.env_remove(name);
                }
                cmd.args([
                    "check",
                    "--format",
                    format,
                    "--fail-on",
                    "none",
                    "--only-rule",
                    rule,
                ]);
                cmd
            };

            let run_shared = |rule: &str| -> String {
                stdout_text(build_shared_cmd("json", rule).assert().success())
            };

            let run_shared_provider_telemetry = |rule: &str| -> serde_json::Value {
                let _ = fs::remove_dir_all(root.join(".polint/cache"));
                let _ = fs::remove_dir_all(root.join(".polint/output"));
                build_shared_cmd("ai-friendly", rule).assert().success();
                let raw = fs::read_to_string(root.join(".polint/output/latest.json"))
                    .expect("ai-friendly latest.json written");
                let _ = fs::remove_dir_all(root.join(".polint/output"));
                serde_json::from_str(&raw).expect("parse latest.json")
            };

            let assert_provider_cache_hit =
                |report: &serde_json::Value, provider_id: &str, label: &str| {
                    let row = report["summary"]["providers"]
                        .as_array()
                        .expect("summary.providers array")
                        .iter()
                        .find(|row| row["provider_id"].as_str() == Some(provider_id))
                        .unwrap_or_else(|| {
                            panic!(
                                "{mode}: missing provider row {provider_id} in {label} telemetry"
                            )
                        });
                    let cache = &row["cache"];
                    let hits = cache["hits"].as_u64().unwrap_or(0);
                    let misses = cache["misses"].as_u64().unwrap_or(u64::MAX);
                    let recomputes = cache["recomputes"].as_u64().unwrap_or(u64::MAX);
                    let writes = cache["writes"].as_u64().unwrap_or(u64::MAX);
                    assert!(
                        hits > 0 && misses == 0 && recomputes == 0 && writes == 0,
                        "{mode}: expected warm shared-cache hit for {provider_id} in {label} \
                         (hits={hits}, misses={misses}, recomputes={recomputes}, writes={writes})"
                    );
                };

            let shared_family_dir = |cache_root: &Path| -> PathBuf {
                let mut families = fs::read_dir(cache_root)
                    .expect("read shared cache root")
                    .filter_map(|entry| {
                        let path = entry.expect("shared cache entry").path();
                        path.is_dir().then_some(path)
                    })
                    .collect::<Vec<_>>();
                families.sort();
                assert_eq!(
                    families.len(),
                    1,
                    "{mode}: expected 1 shared syntax cache family dir under {}",
                    cache_root.display()
                );
                families.pop().expect("single family dir")
            };

            let shard_records = |family: &Path, category: &str| -> BTreeMap<PathBuf, u64> {
                fs::read_dir(family.join(category))
                    .expect("read shared cache category dir")
                    .map(|entry| {
                        let entry = entry.expect("shared cache record entry");
                        let path = entry.path();
                        assert_eq!(
                            path.extension().and_then(|ext| ext.to_str()),
                            Some("bin"),
                            "{mode}: unexpected non-.bin file {} in shared {category}",
                            path.display()
                        );
                        let ino = entry.metadata().expect("record metadata").ino();
                        (path, ino)
                    })
                    .collect()
            };

            let local_non_timing_records = |category: &str| -> Vec<String> {
                fn collect(base: &Path, dir: &Path, out: &mut Vec<String>) {
                    let Ok(entries) = fs::read_dir(dir) else {
                        return;
                    };
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            collect(base, &path, out);
                        } else if path.is_file() {
                            let is_rule_timings = fs::read_to_string(&path)
                                .map(|body| body.contains("\"rule-timings-v1\""))
                                .unwrap_or(false);
                            if !is_rule_timings {
                                let rel = path
                                    .strip_prefix(base)
                                    .unwrap_or(&path)
                                    .to_string_lossy()
                                    .replace('\\', "/");
                                out.push(rel);
                            }
                        }
                    }
                }
                let dir = root.join(".polint/cache").join(category);
                let mut out = Vec::new();
                collect(&dir, &dir, &mut out);
                out.sort();
                out
            };

            let _ = fs::remove_dir_all(root.join(".polint/cache"));
            let shared_narrow = run_shared("restore/imports");
            assert_eq!(
                shared_narrow, narrow_cold,
                "{mode}: shared-cache narrow cold must match local narrow cold"
            );
            assert!(
                shared_cache_root.exists(),
                "{mode}: expected shared syntax cache root {} to be populated",
                shared_cache_root.display()
            );
            let family = shared_family_dir(&shared_cache_root);
            let cold_layers = shard_records(&family, "layers");
            let cold_analysis = shard_records(&family, "analysis");
            assert!(
                cold_layers.len() >= 2 && !cold_analysis.is_empty(),
                "{mode}: expected cold shared run to populate Go and TS layers and analysis shards"
            );
            assert!(
                local_non_timing_records("layers").is_empty()
                    && local_non_timing_records("analysis").is_empty(),
                "{mode}: cold shared run must populate shared syntax cache instead of local cache"
            );

            let _ = fs::remove_dir_all(root.join(".polint/cache"));
            let shared_broad = run_shared("restore/broad");
            assert_eq!(
                shared_broad, broad_validated,
                "{mode}: shared-cache broad warm after narrow cold must match validated broad output"
            );
            assert_eq!(
                shard_records(&family, "layers"),
                cold_layers,
                "{mode}: warm broad run must reuse shared layer records without rewriting"
            );
            assert_eq!(
                shard_records(&family, "analysis"),
                cold_analysis,
                "{mode}: warm broad run must reuse shared analysis records without rewriting"
            );
            assert!(
                local_non_timing_records("analysis").is_empty(),
                "{mode}: warm broad run must hit shared syntax cache without writing local file records"
            );
            // The outer `polint` binary runs `AnalysisKernel` directly for thin
            // hosts and preserves per-provider cache counters in `latest.json`
            // (embedded hosts report through `--format json`, which strips
            // non-deterministic measurements before returning to the wrapper).
            if mode == "thin" {
                let broad_telemetry = run_shared_provider_telemetry("restore/broad");
                assert_provider_cache_hit(&broad_telemetry, "polint.go.syntax", "broad warm");
                assert_provider_cache_hit(&broad_telemetry, "polint.ts.syntax", "broad warm");
                assert_eq!(shard_records(&family, "layers"), cold_layers);
                assert_eq!(shard_records(&family, "analysis"), cold_analysis);
            }

            let _ = fs::remove_dir_all(root.join(".polint/cache"));
            let shared_disjoint = run_shared("restore/ts-components");
            assert_eq!(
                shared_disjoint, runs["restore/ts-components"],
                "{mode}: shared-cache disjoint narrow warm must match validated output"
            );
            assert_eq!(
                shard_records(&family, "layers"),
                cold_layers,
                "{mode}: warm disjoint narrow run must reuse shared layer records without rewriting"
            );
            assert_eq!(
                shard_records(&family, "analysis"),
                cold_analysis,
                "{mode}: warm disjoint narrow run must reuse shared analysis records without rewriting"
            );
            assert!(
                local_non_timing_records("layers").is_empty()
                    && local_non_timing_records("analysis").is_empty(),
                "{mode}: warm disjoint narrow run must hit shared syntax cache without local fallback"
            );
            if mode == "thin" {
                let disjoint_telemetry = run_shared_provider_telemetry("restore/ts-components");
                assert_provider_cache_hit(&disjoint_telemetry, "polint.ts.syntax", "disjoint warm");
                assert_eq!(shard_records(&family, "layers"), cold_layers);
                assert_eq!(shard_records(&family, "analysis"), cold_analysis);
            }
        }
    }

    let mismatches = parity_mismatches(&outputs["thin"], &outputs["embedded"]);
    assert!(
        mismatches.is_empty(),
        "thin and embedded syntax-restore outputs diverged:\n{}",
        mismatches.join("\n\n")
    );
}
