//! Consumer API compatibility.
//!
//! This is an integration test, so it sees `polint` exactly as a repo-local rule pack
//! does: through `polint::sdk::prelude`, with no crate-internal access. Everything here
//! is a *compile-time* assertion — if this file compiles, the shapes downstream rule
//! packs rely on are still available. If it fails to compile, a real consumer breaks.
//!
//! The patterns below are taken from rule packs that exist in the wild, not invented.
//! A rule that computes its own span from byte offsets must build a `Span`; one that
//! reports at a computed line/column must build a `DiagnosticRange`. Both were briefly
//! made impossible by marking those types `#[non_exhaustive]`, which forbids struct
//! literals downstream while buying nothing — every constructor on them already takes
//! all fields positionally, so adding a field breaks callers either way.
//!
//! Enums stay `#[non_exhaustive]` on purpose: new languages and severities are
//! realistic, and there the attribute genuinely does buy room to grow.

use polint::sdk::prelude::*;

/// Rule packs build `Span` when they locate a match themselves rather than reading one
/// off a fact. Struct-literal construction must keep working.
#[test]
fn span_is_constructible_by_struct_literal() {
    let span = Span {
        file: FileId(0),
        start_byte: 0,
        end_byte: 4,
        start_line: 1,
        start_col: 1,
        end_line: 1,
        end_col: 5,
    };
    assert_eq!(span.start_byte, 0);
    assert_eq!(span.end_line, 1);
}

/// Reporting at a computed position requires building a range directly.
#[test]
fn diagnostic_range_is_constructible_by_struct_literal() {
    let range = DiagnosticRange {
        start_line: 3,
        start_col: 7,
        end_line: 3,
        end_col: 11,
    };
    assert_eq!(range.start_line, 3);
    assert_eq!(range.end_col, 11);
}

/// `RuleId` is a public newtype; wrapping a string must keep working.
#[test]
fn rule_id_is_constructible() {
    let id = RuleId("local/example".to_string());
    assert_eq!(id.0, "local/example");
}

/// Comparing and non-exhaustively matching `Language` are the two patterns real rule
/// packs use to scope themselves to one language. Neither may require a wildcard arm.
#[test]
fn language_supports_comparison_and_partial_matching() {
    let language = Language::Go;
    assert!(language == Language::Go);
    assert!(matches!(
        Language::TypeScript,
        Language::TypeScript | Language::Tsx
    ));
}

/// Severity is ordered, and rule packs compare rather than exhaustively match it.
#[test]
fn severity_supports_comparison() {
    assert!(Severity::Error >= Severity::Warn);
    assert!(Severity::Warn >= Severity::Info);
}

/// The diagnostic builder chain that every rule pack uses to report a finding.
#[test]
fn diagnostic_builder_chain_is_available() {
    let diagnostic = Diagnostic::error(
        "local/example".to_string(),
        "src/example.go".to_string(),
        DiagnosticRange {
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 2,
        },
        "example finding",
    )
    .with_evidence("kind", "example".to_string());

    assert_eq!(diagnostic.rule_id, "local/example");
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.evidence.len(), 1);
}

/// `SourceFiles::in_scope` and `SourceFiles::matching_globs` must be callable
/// directly with `ctx.options()` while mutably reporting on `ctx` inside the loop.
#[polint::rule(
    id = "local/consumer-source-files-scope",
    description = "Compile-time witness for SourceFiles scoped iterators.",
    severity = "warn"
)]
fn consumer_source_files_scope_witness(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
) -> RuleResult {
    for file in files.in_scope(ctx.options()) {
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            file.relative_path.clone(),
            DiagnosticRange::point(1, 1),
            "in scope",
        ));
    }
    for file in files.matching_globs(ctx.options()) {
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            file.relative_path.clone(),
            DiagnosticRange::point(1, 1),
            "matching globs",
        ));
    }
    Ok(())
}

#[test]
fn source_files_scoped_iterators_are_available_from_prelude() {
    let _rule: Rule = consumer_source_files_scope_witness();
}

/// Old `polint-macros` expansions construct rules with unique closure types via
/// `make_rule` and `make_rule_with_manifest`; both bridges must stay accepted.
#[test]
fn legacy_macro_closure_bridges_remain_compatible() {
    let tag = String::from("compat");
    let _legacy: Rule = polint::sdk::__private::make_rule(
        move || polint::sdk::__private::RuleMeta {
            id: format!("local/{tag}"),
            description: "Legacy closure bridge witness".to_string(),
            severity: Severity::Warn,
            kind: polint::sdk::__private::RuleKind::Check,
        },
        || polint::sdk::__private::Capabilities::new().syntax(),
        |_db, _ctx| Ok(()),
    );
    let _legacy_manifest: Rule = polint::sdk::__private::make_rule_with_manifest(
        || polint::sdk::__private::RuleMeta {
            id: "local/compat-manifest".to_string(),
            description: "Legacy manifest closure bridge witness".to_string(),
            severity: Severity::Error,
            kind: polint::sdk::__private::RuleKind::Check,
        },
        || polint::sdk::__private::Capabilities::new().imports(),
        vec![polint::sdk::__private::FactViewRequirement::generated(
            "Imports",
            "polint::sdk::facts::Imports<'_>",
            "imports",
            "imports",
        )],
        |_db, _ctx| Ok(()),
    );
}

/// Standalone external `.polint/rules` thin-SDK pack (public SDK imports only,
/// no Rayon dependency) exercising real facts, panic isolation, manifest
/// inspection, and byte-identical JSON diagnostics across `--jobs 1`, `2`, and
/// automatic worker budgets.
#[cfg(all(feature = "engine", feature = "lang-typescript"))]
#[test]
fn standalone_thin_sdk_pack_produces_identical_json_across_job_budgets() {
    use std::path::Path;
    use std::process::Command;

    let polint_crate = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .expect("canonical polint crate dir");
    let repo_root = polint_crate
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let workspace_lock = repo_root.join("Cargo.lock");

    let temp = tempfile::tempdir().expect("temp repo");
    let root = temp.path();
    let rules_dir = root.join(".polint/rules");
    std::fs::create_dir_all(rules_dir.join("src")).expect("rules src dir");
    std::fs::create_dir_all(root.join("src")).expect("repo src dir");

    std::fs::write(
        root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**/*.ts"]

[[rules.config]]
id = "local/no-raw-token"
severity = "error"
banned_token = "SECRET_LITERAL"
"#,
    )
    .expect("write .polint.toml");

    for index in 0..4 {
        std::fs::write(
            root.join(format!("src/module_{index}.ts")),
            format!(
                "import {{ helper }} from \"legacy/mod_{index}\";\n\
                 export function run_{index}() {{ return \"SECRET_LITERAL_{index}\" + helper(); }}\n"
            ),
        )
        .expect("write ts fixture");
    }

    let polint_path = polint_crate.to_string_lossy().replace('\\', "/");
    std::fs::write(
        rules_dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "standalone-thin-sdk-compat"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#
        ),
    )
    .expect("write rules Cargo.toml");
    std::fs::copy(&workspace_lock, rules_dir.join("Cargo.lock")).expect("seed Cargo.lock");

    std::fs::write(
        rules_dir.join("src/main.rs"),
        r#"
use std::process::ExitCode;
use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/no-raw-token",
    description = "Flag forbidden string literals via public SDK facts.",
    severity = "warn"
)]
fn no_raw_token(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    literals: StringLiterals<'_>,
) -> RuleResult {
    let needle = ctx
        .options()
        .settings
        .get("banned_token")
        .and_then(|v| v.as_str())
        .unwrap_or("SECRET_LITERAL")
        .to_string();
    for literal in literals.all() {
        if literal.value.contains(&needle) && files.get(literal.file).is_some() {
            ctx.report(
                Diagnostic::warning(
                    ctx.rule_id(),
                    ctx.file_path(literal.file),
                    literal.span.diagnostic_range(),
                    format!("forbidden literal `{}`", literal.value),
                )
                .with_evidence("literal", literal.value.clone()),
            );
        }
    }
    Ok(())
}

#[polint::rule(
    id = "local/no-legacy-imports",
    description = "Flag legacy imports via public SDK facts.",
    severity = "warn"
)]
fn no_legacy_imports(
    ctx: &mut RuleCtx<'_>,
    imports: Imports<'_>,
    functions: Functions<'_>,
) -> RuleResult {
    let fn_count = functions.all().len();
    for (_, import) in imports.edges() {
        if import.path.starts_with("legacy/") && fn_count > 0 {
            ctx.warn(&import.span, format!("legacy import `{}`", import.path));
        }
    }
    Ok(())
}

#[polint::rule(
    id = "local/isolated-panic",
    description = "Panics to prove thin-host panic isolation.",
    severity = "warn"
)]
fn isolated_panic(_ctx: &mut RuleCtx<'_>, files: SourceFiles<'_>) -> RuleResult {
    if files.iter().next().is_some() {
        panic!("expected isolated panic");
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![
        no_raw_token(),
        no_legacy_imports(),
        isolated_panic(),
    ])
}
"#,
    )
    .expect("write rules main.rs");

    // Verify the standalone thin-SDK pack dependency tree has zero Rayon crates.
    let tree = Command::new(env!("CARGO"))
        .args([
            "tree",
            "--manifest-path",
            rules_dir.join("Cargo.toml").to_str().expect("utf-8 path"),
            "-e",
            "normal,build",
        ])
        .output()
        .expect("run cargo tree");
    assert!(
        tree.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&tree.stderr)
    );
    let tree_stdout = String::from_utf8(tree.stdout).expect("utf-8 tree");
    assert!(
        !tree_stdout.contains("rayon"),
        "thin-SDK pack must not depend on rayon:\n{tree_stdout}"
    );

    let target_dir = root.join("rules-target");
    let run_check = |jobs_arg: Option<&str>| -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_polint"));
        cmd.current_dir(root)
            .env("CARGO_INCREMENTAL", "0")
            .env("POLINT_RULES_TARGET_DIR", &target_dir)
            .env("POLINT_RULES_PROFILE", "dev")
            .env("POLINT_CACHE_STORE", "off")
            .env_remove("POLINT_JOBS")
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ]);
        if let Some(jobs) = jobs_arg {
            cmd.args(["--jobs", jobs]);
        }
        let out = cmd.output().expect("run polint check");
        assert!(
            out.status.success(),
            "polint check (jobs={jobs_arg:?}) failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf-8 JSON output")
    };

    let json_jobs_1 = run_check(Some("1"));
    let json_jobs_2 = run_check(Some("2"));
    let json_auto = run_check(None);

    assert_eq!(
        json_jobs_1, json_jobs_2,
        "thin-SDK JSON output must match between --jobs 1 and --jobs 2"
    );
    assert_eq!(
        json_jobs_1, json_auto,
        "thin-SDK JSON output must match between --jobs 1 and automatic jobs"
    );

    let report: serde_json::Value =
        serde_json::from_str(&json_jobs_1).expect("valid JSON check report");
    let diagnostics = report["diagnostics"].as_array().expect("diagnostics array");
    let token_diags = diagnostics
        .iter()
        .filter(|d| d["rule_id"] == "local/no-raw-token" && d["severity"] == "error")
        .count();
    let import_diags = diagnostics
        .iter()
        .filter(|d| d["rule_id"] == "local/no-legacy-imports")
        .count();
    let panic_diags = diagnostics
        .iter()
        .filter(|d| d["rule_id"] == "internal/local/isolated-panic")
        .count();
    assert_eq!(token_diags, 4, "all 4 literal diagnostics reported");
    assert_eq!(import_diags, 4, "all 4 import diagnostics reported");
    assert_eq!(
        panic_diags, 1,
        "panicking rule isolated into internal error"
    );

    let inspect = Command::new(env!("CARGO_BIN_EXE_polint"))
        .current_dir(root)
        .env("CARGO_INCREMENTAL", "0")
        .env("POLINT_RULES_TARGET_DIR", &target_dir)
        .env("POLINT_RULES_PROFILE", "dev")
        .env("POLINT_CACHE_STORE", "off")
        .args(["inspect", "rule", "--format", "json"])
        .output()
        .expect("run polint inspect rule");
    assert!(
        inspect.status.success(),
        "polint inspect rule failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let inspect_json: serde_json::Value =
        serde_json::from_slice(&inspect.stdout).expect("valid inspect JSON");
    assert_eq!(
        inspect_json["rules"].as_array().expect("rules array").len(),
        3
    );
}
