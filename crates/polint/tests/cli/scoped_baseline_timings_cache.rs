use super::{
    diagnostics, diagnostics_for_rule, path_str_ends_with,
    point_generated_rule_pack_at_local_polint, polint_cmd, stdout_json, stdout_string,
    uniquify_rule_pack_manifest, write_file,
};
use crate::common::repo_root;
use std::fs;
use std::path::Path;

fn write_thin_sdk_rule_pack(root: &Path, main_rs: &str, rule_rs: &str) {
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
    write_file(&root.join(".polint/rules/src/main.rs"), main_rs);
    write_file(&root.join(".polint/rules/src/rule.rs"), rule_rs);
}

fn write_multi_profile_repo(root: &Path) {
    write_file(
        &root.join(".polint.toml"),
        r#"[workspace]
include = ["**/*"]
exclude = ["**/node_modules/**", "**/target/**"]

[rules]
paths = [".polint/rules"]

[profiles.core]
rules = ["local/core-todo"]

[profiles.frontend]
rules = ["local/frontend-todo"]

[[rules.config]]
id = "local/core-todo"
files = ["core/**"]

[[rules.config]]
id = "local/frontend-todo"
files = ["apps/**"]
"#,
    );

    write_thin_sdk_rule_pack(
        root,
        r#"use std::process::ExitCode;

mod rule;

fn main() -> ExitCode {
    polint::runner::run_cli(vec![rule::core_todo(), rule::frontend_todo()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/core-todo",
    description = "Disallow TODO string literals in Go core.",
    severity = "warn"
)]
pub(crate) fn core_todo(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    for literal in literals.iter() {
        let file = ctx.file_path(literal.file);
        if file_in_scope(ctx.options(), &file) && literal.value == "TODO" {
            ctx.report(Diagnostic::warning(
                ctx.rule_id(),
                file,
                literal.span.diagnostic_range(),
                "Avoid TODO literal in core.",
            ));
        }
    }
    Ok(())
}

#[polint::rule(
    id = "local/frontend-todo",
    description = "Disallow TODO string literals in frontend.",
    severity = "warn"
)]
pub(crate) fn frontend_todo(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    for literal in literals.iter() {
        let file = ctx.file_path(literal.file);
        if file_in_scope(ctx.options(), &file) && literal.value == "TODO" {
            ctx.report(Diagnostic::warning(
                ctx.rule_id(),
                file,
                literal.span.diagnostic_range(),
                "Avoid TODO literal in frontend.",
            ));
        }
    }
    Ok(())
}
"#,
    );

    write_file(
        &root.join("core/internal/keep.go"),
        "package internal\n\nconst keep = \"TODO\"\n",
    );
    write_file(
        &root.join("core/internal/fix.go"),
        "package internal\n\nconst fix = \"TODO\"\n",
    );
    write_file(
        &root.join("apps/web/keep.ts"),
        "export const feKeep = \"TODO\";\n",
    );
    write_file(
        &root.join("apps/web/other.ts"),
        "export const feOther = \"TODO\";\n",
    );
}

#[test]
fn scoped_baseline_check_and_update_preserve_other_profiles_paths_and_comments() {
    let temp = tempfile::tempdir().unwrap();
    write_multi_profile_repo(temp.path());

    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create"])
        .assert()
        .success();

    let created = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    let mut core_keep_line = String::new();
    let mut core_fix_line = String::new();
    let mut fe_keep_line = String::new();
    let mut fe_other_line = String::new();
    for line in created.lines() {
        if line.contains("core/internal/keep.go") {
            core_keep_line = line.to_string();
        } else if line.contains("core/internal/fix.go") {
            core_fix_line = line.to_string();
        } else if line.contains("apps/web/keep.ts") {
            fe_keep_line = line.to_string();
        } else if line.contains("apps/web/other.ts") {
            fe_other_line = line.to_string();
        }
    }
    assert!(!core_keep_line.is_empty(), "{created}");
    assert!(!core_fix_line.is_empty(), "{created}");
    assert!(!fe_keep_line.is_empty(), "{created}");
    assert!(!fe_other_line.is_empty(), "{created}");

    // Rewrite with explanatory comments and deliberate non-sorted ordering to
    // verify `polint baseline update` preserves comments and entry order.
    let annotated = format!(
        "# Shared baseline for core and frontend profiles\n\
version: 1\n\
\n\
baseline:\n\
  # Frontend debt (owned by web team)\n\
{fe_other_line} # legacy widget\n\
{fe_keep_line}\n\
\n\
  # Core debt (owned by backend team)\n\
{core_keep_line} # tracked in backlog\n\
{core_fix_line}\n\
ignore: []\n"
    );
    write_file(&temp.path().join(".polint/baseline.yaml"), &annotated);

    // Fix one core entry while leaving all frontend entries untouched.
    write_file(
        &temp.path().join("core/internal/fix.go"),
        "package internal\n\nconst fix = \"DONE\"\n",
    );

    let core_check = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "core",
                "--baseline",
                "--stat",
                "--fail-on",
                "warn",
                "core/internal",
            ])
            .assert()
            .success(),
    );
    assert!(core_check.contains("  existing: 1\n"), "{core_check}");
    assert!(core_check.contains("  fixed: 1\n"), "{core_check}");
    assert!(core_check.contains("  out_of_scope: 2\n"), "{core_check}");

    let fe_check = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "frontend",
                "--baseline",
                "--stat",
                "--fail-on",
                "warn",
                "apps/web",
            ])
            .assert()
            .success(),
    );
    assert!(fe_check.contains("  existing: 2\n"), "{fe_check}");
    assert!(fe_check.contains("  fixed: 0\n"), "{fe_check}");
    assert!(fe_check.contains("  out_of_scope: 2\n"), "{fe_check}");

    let update_out = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["baseline", "update", "--profile", "core", "core/internal"])
            .assert()
            .success(),
    );
    assert!(update_out.contains("with 3 entries"), "{update_out}");
    assert!(update_out.contains("  fixed: 1\n"), "{update_out}");
    assert!(update_out.contains("  out_of_scope: 2\n"), "{update_out}");

    let updated = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert_eq!(
        updated,
        format!(
            "# Shared baseline for core and frontend profiles\n\
version: 1\n\
\n\
baseline:\n\
  # Frontend debt (owned by web team)\n\
{fe_other_line} # legacy widget\n\
{fe_keep_line}\n\
\n\
  # Core debt (owned by backend team)\n\
{core_keep_line} # tracked in backlog\n\
ignore: []\n"
        )
    );

    // Narrowed path update (without `--profile`) and `--only-rule` update both
    // preserve entries outside their narrowed scope.
    write_file(
        &temp.path().join("apps/web/other.ts"),
        "export const feOther = \"DONE\";\n",
    );
    let path_only_update = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["baseline", "update", "apps/web/keep.ts"])
            .assert()
            .success(),
    );
    assert!(
        path_only_update.contains("  existing: 1\n"),
        "{path_only_update}"
    );
    assert!(
        path_only_update.contains("  fixed: 0\n"),
        "{path_only_update}"
    );
    assert!(
        path_only_update.contains("  out_of_scope: 2\n"),
        "{path_only_update}"
    );
    let after_path_update = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(
        after_path_update.contains("apps/web/other.ts"),
        "{after_path_update}"
    );
    assert!(
        after_path_update.contains("core/internal/keep.go"),
        "{after_path_update}"
    );

    let only_rule_update = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["baseline", "update", "--only-rule", "local/frontend-todo"])
            .assert()
            .success(),
    );
    assert!(
        only_rule_update.contains("  fixed: 1\n"),
        "{only_rule_update}"
    );
    assert!(
        only_rule_update.contains("  out_of_scope: 1\n"),
        "{only_rule_update}"
    );
    let after_only_rule = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(
        !after_only_rule.contains("apps/web/other.ts"),
        "{after_only_rule}"
    );
    assert!(
        after_only_rule.contains("apps/web/keep.ts"),
        "{after_only_rule}"
    );
    assert!(
        after_only_rule.contains("core/internal/keep.go"),
        "{after_only_rule}"
    );
}

#[test]
fn check_timings_is_opt_in_and_preserves_byte_stable_default_json_for_thin_and_embedded_hosts() {
    // Thin-SDK rule host
    let thin = tempfile::tempdir().unwrap();
    write_multi_profile_repo(thin.path());

    let plain_a = stdout_string(
        polint_cmd()
            .current_dir(thin.path())
            .args([
                "check",
                "--format",
                "json",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    let plain_b = stdout_string(
        polint_cmd()
            .current_dir(thin.path())
            .args([
                "check",
                "--format",
                "json",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert_eq!(plain_a, plain_b, "plain --format json must be byte-stable");
    let plain_json: serde_json::Value = serde_json::from_str(&plain_a).unwrap();
    for rule in plain_json["summary"]["rules"].as_array().unwrap() {
        assert!(
            rule.get("elapsed_us").is_none(),
            "plain JSON must omit elapsed_us: {plain_json:#?}"
        );
    }

    let timed_json = stdout_json(
        polint_cmd()
            .current_dir(thin.path())
            .args([
                "check",
                "--format",
                "json",
                "--timings",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    let timed_rules = timed_json["summary"]["rules"].as_array().unwrap();
    assert_eq!(timed_rules.len(), 2, "{timed_json:#?}");
    for rule in timed_rules {
        assert!(
            rule["elapsed_us"].as_u64().is_some(),
            "opt-in --timings JSON must report elapsed_us: {timed_json:#?}"
        );
    }

    let timed_human = stdout_string(
        polint_cmd()
            .current_dir(thin.path())
            .args(["check", "--timings", "--no-cache", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        timed_human.contains("Rule timings (slowest first; 2 rules,"),
        "{timed_human}"
    );
    assert!(timed_human.contains("local/core-todo"), "{timed_human}");
    assert!(timed_human.contains("local/frontend-todo"), "{timed_human}");

    // ai-friendly persists elapsed_us in latest.json automatically
    polint_cmd()
        .current_dir(thin.path())
        .args([
            "check",
            "--format",
            "ai-friendly",
            "--no-cache",
            "--fail-on",
            "none",
        ])
        .assert()
        .success();
    let latest_raw = fs::read_to_string(thin.path().join(".polint/output/latest.json")).unwrap();
    let latest_json: serde_json::Value = serde_json::from_str(&latest_raw).unwrap();
    for rule in latest_json["summary"]["rules"].as_array().unwrap() {
        assert!(
            rule["elapsed_us"].as_u64().is_some(),
            "ai-friendly report should retain rule elapsed_us: {latest_json:#?}"
        );
    }

    // Embedded-engine rule host
    let embedded = tempfile::tempdir().unwrap();
    write_file(
        &embedded.path().join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**\"]\n\n[rules]\npaths = [\".polint/rules\"]\n",
    );
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &embedded.path().join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["lang-typescript"] }}

[workspace]
"#
        ),
    );
    uniquify_rule_pack_manifest(&embedded.path().join(".polint/rules/Cargo.toml"));
    write_file(
        &embedded.path().join(".polint/rules/src/main.rs"),
        r#"use polint::sdk::prelude::*;
use std::process::ExitCode;

#[polint::rule(
    id = "local/embedded-todo",
    description = "Embedded host timing check.",
    severity = "warn"
)]
fn embedded_todo(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    for literal in literals.iter() {
        if literal.value == "TODO" {
            ctx.report(Diagnostic::warning(
                ctx.rule_id(),
                ctx.file_path(literal.file),
                literal.span.diagnostic_range(),
                "Avoid TODO.",
            ));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![embedded_todo()])
}
"#,
    );
    write_file(
        &embedded.path().join("src/app.ts"),
        "export const marker = \"TODO\";\n",
    );

    let embedded_plain = stdout_json(
        polint_cmd()
            .current_dir(embedded.path())
            .args([
                "check",
                "--format",
                "json",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert!(
        embedded_plain["summary"]["rules"][0]
            .get("elapsed_us")
            .is_none(),
        "embedded plain JSON must omit elapsed_us: {embedded_plain:#?}"
    );

    let embedded_timed = stdout_json(
        polint_cmd()
            .current_dir(embedded.path())
            .args([
                "check",
                "--format",
                "json",
                "--timings",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert!(
        embedded_timed["summary"]["rules"][0]["elapsed_us"]
            .as_u64()
            .is_some(),
        "embedded --timings JSON must include elapsed_us: {embedded_timed:#?}"
    );

    // Embedded-engine ai-friendly reports also retain rule elapsed_us without
    // requiring explicit --timings (parity with thin-SDK hosts).
    polint_cmd()
        .current_dir(embedded.path())
        .args([
            "check",
            "--format",
            "ai-friendly",
            "--no-cache",
            "--fail-on",
            "none",
        ])
        .assert()
        .success();
    let embedded_latest_raw =
        fs::read_to_string(embedded.path().join(".polint/output/latest.json")).unwrap();
    let embedded_latest_json: serde_json::Value =
        serde_json::from_str(&embedded_latest_raw).unwrap();
    for rule in embedded_latest_json["summary"]["rules"].as_array().unwrap() {
        assert!(
            rule["elapsed_us"].as_u64().is_some(),
            "embedded ai-friendly report should retain rule elapsed_us: {embedded_latest_json:#?}"
        );
    }
}

#[test]
fn cache_status_reports_read_only_sidecar_and_shared_store_without_changing_clean_or_prune() {
    let temp = tempfile::tempdir().unwrap();
    let store_dir = tempfile::tempdir().unwrap();

    write_file(&temp.path().join(".polint/cache/analysis/a.json"), "{}");
    write_file(
        &temp.path().join(".polint/cache/sidecar/go/go-entry.ndjson"),
        "1234567890",
    );
    write_file(
        &temp.path().join(".polint/cache/sidecar/ts/ts-entry.ndjson"),
        "12345",
    );
    write_file(
        &store_dir.path().join("rule-hosts/ab/host1.json"),
        "{\"key\":\"host1\"}",
    );
    write_file(
        &store_dir.path().join("blobs/cd/deadbeef"),
        "binary-payload-bytes",
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .env_remove("POLINT_RULES_TARGET_DIR")
            .env("POLINT_CACHE_STORE", store_dir.path())
            .env("POLINT_CACHE_STORE_MAX_MB", "512")
            .args(["cache", "status", "--format", "json"])
            .assert()
            .success(),
    );

    // Managed totals exclude sidecar and shared_store.
    assert_eq!(json["total_files"], 1, "{json:#?}");
    assert_eq!(json["total_bytes"], 2, "{json:#?}");
    assert_eq!(json["categories"].as_array().unwrap().len(), 7, "{json:#?}");

    // Read-only sidecar section reports total + go/ts families.
    assert_eq!(json["sidecar"]["exists"], true, "{json:#?}");
    assert_eq!(json["sidecar"]["files"], 2, "{json:#?}");
    assert_eq!(json["sidecar"]["bytes"], 15, "{json:#?}");
    assert!(
        path_str_ends_with(
            json["sidecar"]["path"].as_str().unwrap(),
            ".polint/cache/sidecar"
        ),
        "{json:#?}"
    );
    let families = json["sidecar"]["families"].as_array().unwrap();
    assert_eq!(families.len(), 2, "{json:#?}");
    assert_eq!(families[0]["name"], "go");
    assert_eq!(families[0]["files"], 1);
    assert_eq!(families[0]["bytes"], 10);
    assert_eq!(families[1]["name"], "ts");
    assert_eq!(families[1]["files"], 1);
    assert_eq!(families[1]["bytes"], 5);

    // Read-only shared_store section reports entries, blobs, size, and budget.
    assert_eq!(json["shared_store"]["exists"], true, "{json:#?}");
    assert_eq!(json["shared_store"]["entries"], 1, "{json:#?}");
    assert_eq!(json["shared_store"]["blobs"], 1, "{json:#?}");
    assert_eq!(json["shared_store"]["files"], 2, "{json:#?}");
    assert_eq!(json["shared_store"]["bytes"], 35, "{json:#?}");
    assert_eq!(
        json["shared_store"]["budget_bytes"],
        512_u64 * 1024 * 1024,
        "{json:#?}"
    );

    // Human output includes both read-only sections.
    let human = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .env_remove("POLINT_RULES_TARGET_DIR")
            .env("POLINT_CACHE_STORE", store_dir.path())
            .env("POLINT_CACHE_STORE_MAX_MB", "512")
            .args(["cache", "status"])
            .assert()
            .success(),
    );
    assert!(
        human.contains("Sidecar cache (self-bounded, read-only): 15 B across 2 files (present)"),
        "{human}"
    );
    assert!(human.contains("  - go: 1 file, 10 B (present)"), "{human}");
    assert!(human.contains("  - ts: 1 file, 5 B (present)"), "{human}");
    assert!(
        human.contains(
            "Shared rule-host store (all repositories, read-only): 35 B across 2 files (1 entry, 1 blob, 512.0 MiB budget, present)"
        ),
        "{human}"
    );

    // POLINT_CACHE_STORE=off omits shared_store from JSON and human output.
    let off_json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .env_remove("POLINT_RULES_TARGET_DIR")
            .env("POLINT_CACHE_STORE", "off")
            .args(["cache", "status", "--format", "json"])
            .assert()
            .success(),
    );
    assert!(off_json.get("shared_store").is_none(), "{off_json:#?}");

    assert!(temp.path().join(".polint/cache/analysis/a.json").exists());

    // `cache prune` and `cache clean` leave sidecar and shared_store untouched.
    // Remove `POLINT_RULES_TARGET_DIR` so this temp repo's `cache clean` does
    // not touch the shared test rules target directory used by sibling tests.
    polint_cmd()
        .current_dir(temp.path())
        .env_remove("POLINT_RULES_TARGET_DIR")
        .env("POLINT_CACHE_STORE", store_dir.path())
        .args(["cache", "prune", "--max-size-mb", "0"])
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .env_remove("POLINT_RULES_TARGET_DIR")
        .env("POLINT_CACHE_STORE", store_dir.path())
        .args(["cache", "clean"])
        .assert()
        .success();

    assert!(!temp.path().join(".polint/cache/analysis/a.json").exists());

    assert!(
        temp.path()
            .join(".polint/cache/sidecar/go/go-entry.ndjson")
            .exists()
    );
    assert!(
        temp.path()
            .join(".polint/cache/sidecar/ts/ts-entry.ndjson")
            .exists()
    );
    assert!(store_dir.path().join("rule-hosts/ab/host1.json").exists());
    assert!(store_dir.path().join("blobs/cd/deadbeef").exists());
}

#[test]
fn external_rule_pack_uses_source_files_scoped_iterators_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "source-scope-check"])
        .assert()
        .success();
    point_generated_rule_pack_at_local_polint(temp.path());

    write_file(
        &temp.path().join(".polint.toml"),
        r#"[workspace]
include = ["**/*"]

[rules]
paths = [".polint/rules"]

[[rules.config]]
id = "local/source-scope-check"
files = ["src/**/*.ts"]
allow_files = ["**/generated/**"]
allow = ["src/allowed.ts"]
"#,
    );
    write_file(
        &temp.path().join(".polint/rules/src/main.rs"),
        r#"use polint::sdk::prelude::*;
use std::process::ExitCode;

#[polint::rule(
    id = "local/source-scope-check",
    description = "Verify SourceFiles::in_scope and SourceFiles::matching_globs from an external rule pack.",
    severity = "warn"
)]
fn source_scope_check(ctx: &mut RuleCtx<'_>, files: SourceFiles<'_>) -> RuleResult {
    for file in files.in_scope(ctx.options()) {
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            file.relative_path.clone(),
            DiagnosticRange::point(1, 1),
            "in_scope match",
        ));
    }
    for file in files.matching_globs(ctx.options()) {
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            file.relative_path.clone(),
            DiagnosticRange::point(2, 1),
            "matching_globs match",
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![source_scope_check()])
}
"#,
    );

    write_file(&temp.path().join("src/checked.ts"), "export const a = 1;\n");
    write_file(&temp.path().join("src/allowed.ts"), "export const b = 2;\n");
    write_file(
        &temp.path().join("src/generated/skip.ts"),
        "export const c = 3;\n",
    );
    write_file(&temp.path().join("other/out.ts"), "export const d = 4;\n");

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let found = diagnostics_for_rule(&json, "local/source-scope-check");
    assert_eq!(diagnostics(&json).len(), 3, "{json:#?}");
    let pairs: Vec<(&str, &str)> = found
        .iter()
        .map(|d| (d["file"].as_str().unwrap(), d["message"].as_str().unwrap()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("src/allowed.ts", "matching_globs match"),
            ("src/checked.ts", "in_scope match"),
            ("src/checked.ts", "matching_globs match"),
        ],
        "{json:#?}"
    );
}

#[test]
fn only_rule_with_panicking_rule_preserves_baseline_and_reports_internal_error() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**\"]\n\n[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_thin_sdk_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;

mod rule;

fn main() -> ExitCode {
    polint::runner::run_cli(vec![rule::panicky(), rule::healthy()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/panicky",
    description = "Rule that panics when invoked.",
    severity = "warn"
)]
pub(crate) fn panicky(_ctx: &mut RuleCtx<'_>, _files: SourceFiles<'_>) -> RuleResult {
    panic!("simulated rule failure");
}

#[polint::rule(
    id = "local/healthy",
    description = "Healthy sibling rule.",
    severity = "warn"
)]
pub(crate) fn healthy(ctx: &mut RuleCtx<'_>, files: SourceFiles<'_>) -> RuleResult {
    for file in files.iter() {
        if file.source.contains("FLAG") {
            ctx.report(Diagnostic::warning(
                ctx.rule_id(),
                file.relative_path.clone(),
                DiagnosticRange::point(1, 1),
                "Flagged file.",
            ));
        }
    }
    Ok(())
}
"#,
    );
    write_file(&temp.path().join("src/a.ts"), "export const x = 1;\n");
    write_file(
        &temp.path().join(".polint/baseline.yaml"),
        "\
version: 1
baseline:
  - 'local/panicky deadbeef00000001 src/a.ts'
  - 'local/healthy deadbeef00000002 src/a.ts'
ignore: []
",
    );

    let check_out = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--baseline",
                "--only-rule",
                "local/panicky",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert!(
        check_out.contains("internal/local/panicky"),
        "--only-rule must surface the panicking rule's internal diagnostic:\n{check_out}"
    );
    assert!(check_out.contains("  fixed: 0\n"), "{check_out}");
    assert!(check_out.contains("  out_of_scope: 2\n"), "{check_out}");

    let update_out = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["baseline", "update", "--only-rule", "local/panicky"])
            .assert()
            .success(),
    );
    assert!(update_out.contains("  fixed: 0\n"), "{update_out}");
    assert!(update_out.contains("  out_of_scope: 2\n"), "{update_out}");

    let after = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(
        after.contains("local/panicky deadbeef00000001 src/a.ts"),
        "panicking rule's baseline entry must survive scoped update:\n{after}"
    );
    assert!(
        after.contains("local/healthy deadbeef00000002 src/a.ts"),
        "sibling rule's baseline entry must survive scoped update:\n{after}"
    );
}

#[test]
fn source_only_profile_baseline_update_preserves_parser_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"[workspace]
include = ["src/**"]

[rules]
paths = [".polint/rules"]

[profiles.source]
rules = ["local/source-only"]

[profiles.syntax]
rules = ["local/syntax-rule"]
"#,
    );
    write_thin_sdk_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;

mod rule;

fn main() -> ExitCode {
    polint::runner::run_cli(vec![rule::source_only(), rule::syntax_rule()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/source-only",
    description = "SourceFiles-only rule that does not schedule language parsers.",
    severity = "warn"
)]
pub(crate) fn source_only(ctx: &mut RuleCtx<'_>, files: SourceFiles<'_>) -> RuleResult {
    for file in files.in_scope(ctx.options()) {
        if file.source.contains("SOURCE_DEBT") {
            ctx.report(Diagnostic::warning(
                ctx.rule_id(),
                file.relative_path.clone(),
                DiagnosticRange::point(1, 1),
                "Source debt marker.",
            ));
        }
    }
    Ok(())
}

#[polint::rule(
    id = "local/syntax-rule",
    description = "Syntax rule that schedules the TS parser.",
    severity = "warn"
)]
pub(crate) fn syntax_rule(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    for literal in literals.iter() {
        if literal.value == "SYNTAX_DEBT" {
            ctx.report(Diagnostic::warning(
                ctx.rule_id(),
                ctx.file_path(literal.file),
                literal.span.diagnostic_range(),
                "Syntax debt marker.",
            ));
        }
    }
    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/broken.ts"),
        "export const broken = (;\n",
    );
    write_file(
        &temp.path().join("src/debt.ts"),
        "export const ok = \"SOURCE_DEBT\";\n",
    );

    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create"])
        .assert()
        .success();
    let initial = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(
        initial.contains("parser/ts ") && initial.contains("src/broken.ts"),
        "initial baseline should capture parser/ts diagnostic:\n{initial}"
    );
    assert!(
        initial.contains("local/source-only "),
        "initial baseline should capture source-only finding:\n{initial}"
    );

    // Updating the baseline under the SourceFiles-only profile must NOT treat
    // `parser/ts` as fixed because the TS syntax parser did not run.
    let update_out = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["baseline", "update", "--profile", "source"])
            .assert()
            .success(),
    );
    assert!(update_out.contains("  existing: 1\n"), "{update_out}");
    assert!(update_out.contains("  fixed: 0\n"), "{update_out}");
    assert!(update_out.contains("  out_of_scope: 1\n"), "{update_out}");

    let after = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(
        after.contains("parser/ts ") && after.contains("src/broken.ts"),
        "source-only profile update must preserve parser/ts baseline entry:\n{after}"
    );

    // Subsequent full check with `--baseline --new-only` remains clean.
    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--baseline", "--new-only", "--fail-on", "error"])
        .assert()
        .success();
}

#[cfg(unix)]
#[test]
fn older_embedded_host_rejecting_timings_degrades_on_ai_friendly_and_explains_upgrade_on_timings() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**\"]\n",
    );
    write_file(&temp.path().join("src/a.ts"), "export const ok = 1;\n");

    let host_script = temp.path().join("fake-old-embedded-host.sh");
    write_file(
        &host_script,
        r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--polint-host-manifest" ]; then
    echo "polint-local-rules: unexpected argument \`--polint-host-manifest\`" >&2
    exit 2
  fi
  if [ "$arg" = "--timings" ]; then
    echo "polint-local-rules: unexpected argument \`--timings\` for \`check\`" >&2
    exit 2
  fi
done
cat <<'EOF'
{"version":2,"tool":{"name":"polint-local-rules","version":"0.6.2"},"diagnostics":[],"summary":{"rules":[{"rule_id":"local/old","planned":true,"capabilities_ok":true,"files_in_scope":1,"diagnostics_emitted":0,"outcome":"analyzed","observed_events":0}],"providers":[],"budgets":[]}}
EOF
"#,
    );
    let mut perms = fs::metadata(&host_script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&host_script, perms).unwrap();

    // Plain JSON succeeds without passing `--timings`.
    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .env("POLINT_DELEGATED_HOST_BIN", &host_script)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(json["summary"]["rules"][0]["rule_id"], "local/old");

    // `--format ai-friendly` transparently retries without `--timings`.
    polint_cmd()
        .current_dir(temp.path())
        .env("POLINT_DELEGATED_HOST_BIN", &host_script)
        .args(["check", "--format", "ai-friendly", "--fail-on", "none"])
        .assert()
        .success();
    let latest_raw = fs::read_to_string(temp.path().join(".polint/output/latest.json")).unwrap();
    let latest: serde_json::Value = serde_json::from_str(&latest_raw).unwrap();
    assert_eq!(latest["summary"]["rules"][0]["rule_id"], "local/old");

    // Explicit `--timings` surfaces an actionable upgrade error instead of a raw flag failure.
    let assert = polint_cmd()
        .current_dir(temp.path())
        .env("POLINT_DELEGATED_HOST_BIN", &host_script)
        .args(["check", "--timings", "--fail-on", "none"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("does not support `--timings`") && stderr.contains("thin SDK"),
        "expected upgrade hint on explicit --timings against old embedded host:\n{stderr}"
    );
}
