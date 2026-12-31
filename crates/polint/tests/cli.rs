#![cfg(feature = "engine")]

#[cfg(feature = "lang-typescript")]
#[path = "cli/app_models.rs"]
mod app_models;
mod common;
#[cfg(feature = "lang-typescript")]
#[path = "cli/corrections.rs"]
mod corrections;

#[cfg(feature = "lang-go")]
#[path = "cli/go_flows.rs"]
mod go_flows;
#[cfg(all(unix, feature = "lang-go", feature = "lang-typescript"))]
#[path = "cli/shared_syntax.rs"]
mod shared_syntax;

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
#[path = "cli/scoped_baseline_timings_cache.rs"]
mod scoped_baseline_timings_cache;

use assert_cmd::assert::Assert;
use common::*;
use predicates::prelude::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn point_generated_rule_pack_at_local_polint(root: &Path) {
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

fn write_phase41_rule_pack(root: &Path, main_rs: &str, rule_rs: &str) {
    let rules_dir = root.join(".polint/rules");
    fs::create_dir_all(rules_dir.join("src")).unwrap();
    write_file(&rules_dir.join("src/main.rs"), main_rs);
    write_file(&rules_dir.join("src/rule.rs"), rule_rs);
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
    point_generated_rule_pack_at_local_polint(root);
}

fn path_str_ends_with(path: &str, suffix: &str) -> bool {
    path.replace('\\', "/").ends_with(suffix)
}

fn assert_schema_object_is_closed(value: &serde_json::Value, label: &str) {
    assert_eq!(
        value.get("additionalProperties"),
        Some(&serde_json::Value::Bool(false)),
        "{label} schema object must reject unknown properties"
    );
}

/// Test rule packs build in one shared rules target directory. A test's rule
/// pack keeps its name from run to run, so a re-run rebuilds that host in place
/// instead of adding another, while tests running at the same time never share
/// one.
#[test]
fn a_test_rule_pack_is_named_the_same_on_every_run() {
    let manifest = |dir: &Path| dir.join("repo/.polint/rules/Cargo.toml");
    let first = tempfile::tempdir().expect("first run's temporary directory");
    let second = tempfile::tempdir().expect("second run's temporary directory");
    let name = rule_pack_suffix(&manifest(first.path()));
    assert_eq!(name, rule_pack_suffix(&manifest(second.path())));

    let path = manifest(second.path());
    let another_test = std::thread::Builder::new()
        .name("another_test".to_string())
        .spawn(move || rule_pack_suffix(&path))
        .expect("spawn another test's thread")
        .join()
        .expect("name another test's rule pack");
    assert_ne!(name, another_test);
    assert_ne!(
        name,
        rule_pack_suffix(&second.path().join("other/.polint/rules/Cargo.toml"))
    );
}

#[test]
fn root_artifact_guard_clears_root_outputs_and_preserves_dependencies() {
    let target = tempfile::tempdir().expect("temp target dir");
    let debug = target.path().join("debug");
    let pkg = "polint-thin-sdk-test-thin-0123456789abcdef";
    let pkg_crate = "polint_thin_sdk_test_thin_0123456789abcdef";
    let helper = "polint-thin-sdk-test-thin-0123456789abcdef-helper";
    let helper_crate = "polint_thin_sdk_test_thin_0123456789abcdef_helper";
    let sibling_pkg = "polint-thin-sdk-test-thin-0123456789abcdef-extra";
    let sibling_crate = "polint_thin_sdk_test_thin_0123456789abcdef_extra";

    let root_files = [
        debug.join(format!("{pkg}{}", std::env::consts::EXE_SUFFIX)),
        debug.join(format!("{pkg}.d")),
        debug.join(format!("{pkg_crate}.pdb")),
        debug.join(format!("{pkg}.dSYM/Contents/Info.plist")),
        debug.join(format!("{helper}{}", std::env::consts::EXE_SUFFIX)),
        debug.join(format!("{helper}.d")),
        debug.join(format!("{helper_crate}.pdb")),
        debug.join(format!(
            ".fingerprint/{pkg}-deadbeef01234567/invoked.timestamp"
        )),
        debug.join(format!(
            ".fingerprint/{helper}-feedface01234567/invoked.timestamp"
        )),
        debug.join(format!("deps/{pkg_crate}-deadbeef01234567")),
        debug.join(format!("deps/{pkg_crate}-deadbeef01234567.d")),
        debug.join(format!("deps/{helper_crate}-feedface01234567")),
        debug.join(format!(
            "deps/f83c33daae02592e-truncated_helper-feedface01234567.{helper_crate}.14d5417b-cgu.0.rcgu.o"
        )),
        debug.join(format!(
            "incremental/{pkg_crate}-2wy5hgqpetk24/s-1/dep-graph.bin"
        )),
    ];
    let kept_files = [
        debug.join("deps/libpolint-0123456789abcdef.rlib"),
        debug.join("deps/libserde_json-abcdef0123456789.rlib"),
        debug.join(".fingerprint/polint-0123456789abcdef/invoked.timestamp"),
        debug.join(format!("{sibling_pkg}{}", std::env::consts::EXE_SUFFIX)),
        debug.join(format!("deps/{sibling_crate}-1122334455667788")),
        debug.join(format!(
            "deps/a1b2c3d4-truncated_extra-1122334455667788.{sibling_crate}.99887766-cgu.0.rcgu.o"
        )),
        debug.join(format!(
            ".fingerprint/{sibling_pkg}-1122334455667788/invoked.timestamp"
        )),
        debug.join(format!(
            "incremental/{sibling_crate}-3xz9kqm12ab34/s-1/dep-graph.bin"
        )),
    ];
    for path in root_files.iter().chain(kept_files.iter()) {
        write_file(path, "artifact");
    }

    let lease_path = target.path().join(format!("polint-hosts/{pkg}.lock"));
    {
        let _guard = RuleHostRootArtifactGuard::new(
            target.path().to_path_buf(),
            pkg.to_string(),
            vec![helper.to_string()],
        );
        // While the guard is alive, an eviction sweep attempting an exclusive
        // lock on the lease file must see it held shared and skip this host.
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lease_path)
            .expect("guard must create package lease file");
        assert!(
            probe.try_lock().is_err(),
            "exclusive lock on {} must fail while guard holds shared lease",
            lease_path.display()
        );
        for path in &root_files {
            assert!(
                !path.exists(),
                "guard constructor must remove stale root artifact {}",
                path.display()
            );
        }
        for path in &kept_files {
            assert!(
                path.exists(),
                "guard constructor must preserve shared dependency or sibling {}",
                path.display()
            );
        }
        for path in &root_files {
            write_file(path, "fresh");
        }
    }

    let probe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lease_path)
        .expect("lease file remains openable after guard drop");
    assert!(
        probe.try_lock().is_ok(),
        "exclusive lock on {} must succeed after guard drops",
        lease_path.display()
    );
    for path in &root_files {
        assert!(
            !path.exists(),
            "guard drop must clean root artifact {}",
            path.display()
        );
    }
    for path in &kept_files {
        assert!(
            path.exists(),
            "guard drop must preserve shared dependency or sibling {}",
            path.display()
        );
    }
}

#[test]
fn top_level_help_only_lists_supported_public_commands() {
    let help = polint_help(&["--help"]);

    for command in [
        "init",
        "add-skill",
        "new-rule",
        "baseline",
        "cache",
        "corrections",
        "inspect",
        "facts",
        "unknowns",
        "explain",
        "test",
        "check",
        "review",
        "ignores",
    ] {
        assert!(help.contains(command), "help should list {command}: {help}");
    }
    for command in ["test-rules", "profile-rules", "graph"] {
        assert!(
            !help.contains(command),
            "help should not expose internal command {command}: {help}"
        );
    }
    assert!(
        help.contains("polint check --format ai-friendly --fail-on none"),
        "top-level help should guide AI agents to compact output: {help}"
    );
}

#[test]
fn facts_list_json_is_stable_and_public_only() {
    let run = || {
        stdout_string(
            polint_cmd()
                .args(["facts", "list", "--format", "json"])
                .assert()
                .success(),
        )
    };
    let first = run();
    let second = run();
    assert_eq!(first, second);

    let value: serde_json::Value = serde_json::from_str(&first)
        .unwrap_or_else(|error| panic!("facts list stdout was not JSON: {error}\n{first}"));
    assert_eq!(value["version"], 1);
    assert_eq!(value["tool"]["name"], "polint");
    let views = value["views"].as_array().expect("views should be an array");
    assert!(views.iter().any(|view| {
        view["capability"] == "resolved_imports"
            && view["stability"] == "stable"
            && view["unknowns"] == true
    }));
    assert!(views.iter().any(|view| {
        view["capability"] == "file_metrics"
            && view["stability"] == "stable"
            && view["sampling"] == true
            && view["unknowns"] == false
    }));
    let view_for = |capability: &str| {
        views
            .iter()
            .find(|view| view["capability"] == capability)
            .unwrap_or_else(|| panic!("missing facts list view for {capability}: {views:#?}"))
    };
    let stability_for = |capability: &str| {
        view_for(capability)["stability"]
            .as_str()
            .unwrap_or_else(|| panic!("missing stability for {capability}: {views:#?}"))
            .to_string()
    };
    for capability in ["events", "calls", "control_flow", "dataflow"] {
        assert_eq!(stability_for(capability), "preview");
        assert_eq!(view_for(capability)["unknowns"], true);
    }
    for capability in ["call_graph", "go_types"] {
        assert_eq!(stability_for(capability), "preview");
    }
    assert_eq!(stability_for("cfg"), "reserved");

    for marker in [
        "polint.data_flow",
        "polint.evidence",
        "polint.refined_calls",
        "analysis_kernel",
        "output_hash",
        "/Users/",
    ] {
        assert!(
            !first.contains(marker),
            "facts list JSON leaked private marker `{marker}`:\n{first}"
        );
    }
}

#[test]
fn facts_sample_requires_or_applies_bounded_limit() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "export function answer(): number { return 42; }\n",
    );

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "facts",
                "sample",
                "--cap",
                "file_metrics",
                "--limit",
                "1",
                "--format",
                "json",
            ])
            .assert()
            .success(),
    );

    assert_eq!(value["version"], 1);
    assert_eq!(value["capability"], "file_metrics");
    assert_eq!(value["limit"], 1);
    assert_eq!(value["sampled"], 1);
    assert_eq!(value["rows"][0]["file"], "src/app.ts");

    let unsupported = output_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["facts", "sample", "--cap", "dataflow", "--format", "json"])
            .assert()
            .failure(),
    );
    assert!(
        unsupported.contains("does not support sampling yet"),
        "{unsupported}"
    );
    assert!(
        unsupported.contains("docs/facts/data-flow.md"),
        "{unsupported}"
    );
}

#[test]
fn unknowns_json_reports_public_setup_and_resolution_gaps() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "import missing from './missing';\nexport const answer = missing;\n",
    );

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["unknowns", "--cap", "resolved_imports", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(value["version"], 1);
    assert_eq!(value["capability"], "resolved_imports");
    assert_eq!(value["rows"][0]["reason"], "not_found");
    assert_eq!(value["rows"][0]["precision"], "none");

    let unsupported_stable = output_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["unknowns", "--cap", "file_metrics", "--format", "json"])
            .assert()
            .code(2),
    );
    assert!(
        unsupported_stable.contains("\"status\": \"unsupported\""),
        "{unsupported_stable}"
    );
    assert!(
        unsupported_stable.contains("docs/facts/metrics.md"),
        "{unsupported_stable}"
    );

    let dataflow = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["unknowns", "--cap", "dataflow", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(dataflow["capability"], "dataflow");
    assert_eq!(
        dataflow["rows"].as_array().map(Vec::len),
        Some(0),
        "{dataflow:#?}"
    );
}

#[test]
fn inspect_unknowns_json_reports_consolidated_and_cap_filtered_rows() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "import missing from './missing';\nexport const answer = missing;\n",
    );

    let consolidated = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "unknowns", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(consolidated["version"], 1);
    assert_eq!(consolidated["capability"], "all");
    let rows = consolidated["rows"].as_array().expect("unknown rows");
    let import_row = rows
        .iter()
        .find(|row| row["reason"] == "not_found")
        .unwrap_or_else(|| panic!("missing import-resolution unknown row: {consolidated:#?}"));
    assert_eq!(import_row["category"], "missing_fact");
    assert!(import_row.get("provider").is_none());
    assert!(import_row.get("family").is_none());
    assert!(import_row.get("source_stable_key").is_none());

    let filtered = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "inspect",
                "unknowns",
                "--cap",
                "resolved_imports",
                "--format",
                "json",
            ])
            .assert()
            .success(),
    );
    assert_eq!(filtered["capability"], "resolved_imports");
    assert_eq!(filtered["rows"][0]["category"], "missing_fact");

    let dataflow = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "inspect", "unknowns", "--cap", "dataflow", "--format", "json",
            ])
            .assert()
            .success(),
    );
    assert_eq!(dataflow["capability"], "dataflow");
    assert_eq!(
        dataflow["rows"].as_array().map(Vec::len),
        Some(0),
        "{dataflow:#?}"
    );
}

#[test]
fn inspect_unknowns_default_requests_preview_policy_unknowns() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        r#"export function handler(cb: () => void) {
  cb();
}
"#,
    );

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "unknowns", "--format", "json"])
            .assert()
            .success(),
    );
    let rows = value["rows"].as_array().expect("unknown rows");

    assert!(
        rows.iter().any(|row| {
            row["docs_path"] == "docs/facts/data-flow.md"
                && row["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("unresolved_calls"))
        }),
        "unfiltered inspect unknowns should request preview policy/dataflow facts: {value:#?}"
    );
}

#[test]
fn unknowns_json_does_not_report_external_imports_as_unknowns() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "import React from 'react';\nexport const element = React.createElement('div');\n",
    );

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["unknowns", "--cap", "resolved_imports", "--format", "json"])
            .assert()
            .success(),
    );

    assert_eq!(value["capability"], "resolved_imports");
    assert!(value["rows"].as_array().expect("rows").is_empty());
}

#[test]
fn unknowns_json_schema_rejects_internal_extra_fields() {
    let schema: serde_json::Value = serde_json::from_str(include_str!(
        "../../../docs/schemas/polint-unknowns-v1.json"
    ))
    .expect("unknowns schema parses");
    assert_schema_object_is_closed(&schema, "root");

    let tool = schema
        .pointer("/properties/tool")
        .expect("schema has tool object");
    assert_schema_object_is_closed(tool, "tool");

    let row = schema
        .pointer("/properties/rows/items")
        .expect("schema has row object");
    assert_schema_object_is_closed(row, "row");
    let row_properties = row
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .expect("row has properties");
    for internal in ["provider", "family", "source_stable_key"] {
        assert!(
            !row_properties.contains_key(internal),
            "unknowns row schema must not expose internal field `{internal}`"
        );
    }

    let span = schema
        .pointer("/properties/rows/items/properties/span")
        .expect("schema has span object");
    assert_schema_object_is_closed(span, "span");
}

#[test]
fn inspect_unknowns_json_reports_go_provider_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("go.mod"),
        "module example.com/app\n\ngo 1.24\n",
    );
    write_file(
        &temp.path().join("src/main.go"),
        "package main\n\nfunc main() {}\n",
    );
    let missing_frontend = temp.path().join("missing-polint-go-frontend");

    // A stage that did not run is an error, not an empty answer.
    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .env("POLINT_GO_FRONTEND", &missing_frontend)
            .args(["inspect", "unknowns", "--format", "json"])
            .assert()
            .code(1),
    );
    let rows = value["rows"].as_array().expect("unknown rows");

    assert!(rows.iter().any(|row| {
        row["category"] == "go_packages_load_failed"
            && row["suggested_artifact"] == "go_setup"
            && row.get("provider").is_none()
            && row.get("family").is_none()
            && row.get("source_stable_key").is_none()
    }));
    assert!(rows.iter().any(|row| {
        row["category"] == "provider_failed"
            && row["file"] == "<workspace>"
            && row["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("the Go semantic sidecar did not run"))
    }));
    let rendered = serde_json::to_string(&value).unwrap();
    assert!(!rendered.contains("polint.go.semantic"));
    assert!(!rendered.contains("GoSemanticDiagnostic"));
    assert!(!rendered.contains("source_stable_key"));
}

#[test]
fn explain_json_reports_rule_capability_plan() {
    let temp = fixture_workspace();
    point_generated_rule_pack_at_local_polint(temp.path());

    let first = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "explain",
                "--rule",
                "custom/no-raw-colors",
                "--format",
                "json",
            ])
            .assert()
            .success(),
    );
    let second = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "explain",
                "--rule",
                "custom/no-raw-colors",
                "--format",
                "json",
            ])
            .assert()
            .success(),
    );
    assert_eq!(first, second);
    let value: serde_json::Value = serde_json::from_str(&first)
        .unwrap_or_else(|error| panic!("explain stdout was not JSON: {error}\n{first}"));
    assert_eq!(value["version"], 1);
    assert_eq!(value["scope"], "custom/no-raw-colors");
    assert_eq!(value["rules"][0]["rule_id"], "custom/no-raw-colors");
    assert!(
        value["public_capabilities"]
            .as_array()
            .is_some_and(|rows| { rows.iter().any(|row| row["capability"] == "references") })
    );
}

#[test]
fn phase41_public_promotion_baseline_no_leak() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "export function answer(): number { return 42; }\n",
    );

    let mut surface = String::new();
    surface.push_str(&output_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    ));
    surface.push_str(&polint_help(&["--help"]));
    surface.push_str(&source_tree_text(
        &repo_root().join("crates/polint/src/sdk"),
    ));
    surface.push_str(&source_tree_text(
        &repo_root().join("crates/polint/src/runner"),
    ));
    surface
        .push_str(&fs::read_to_string(repo_root().join("README.md")).expect("README should exist"));

    for marker in [
        "polint.data_flow",
        "polint.evidence",
        "polint.refined_calls",
        "polint.direct_calls",
        "polint.summary",
        "polint.eval",
        "EvidenceStore",
        "DemandQueryEngine",
        "RefinedCall",
        "TypeValueAlias",
        "BenchmarkAdapter",
    ] {
        assert!(
            !surface.contains(marker),
            "stable public surface leaked private implementation marker `{marker}`"
        );
    }

    let data_flow = fs::read_to_string(repo_root().join("docs/facts/data-flow.md")).unwrap();
    let evidence = fs::read_to_string(repo_root().join("docs/facts/evidence.md")).unwrap();
    assert!(data_flow.contains("v1.4 preview SDK view"));
    assert!(data_flow.contains("raw data-flow graph APIs remain"));
    assert!(evidence.contains("not a public SDK fact view"));
}

#[test]
fn generated_skills_describe_phase41_public_surface() {
    for path in [
        ".claude/skills/polint/SKILL.md",
        ".agents/skills/polint/SKILL.md",
        "crates/polint/src/cli/skill.rs",
    ] {
        let source = fs::read_to_string(repo_root().join(path)).unwrap();
        for required in [
            "use polint::sdk::prelude::*",
            "polint inspect rule --format json",
            "polint test --format json",
            "polint facts list --format json",
            "polint unknowns --cap references --format json",
            "polint explain --rule",
        ] {
            assert!(
                source.contains(required),
                "{path} should mention `{required}`"
            );
        }
        assert!(
            !source.contains("use polint::core"),
            "{path} should not promote direct core imports"
        );
        assert!(
            !source.contains("analysis_kernel::"),
            "{path} should not promote analysis kernel imports"
        );
        assert!(source.contains("DataFlow<'_>"));
        assert!(source.contains("reserved"));
    }
}

#[test]
fn phase41_public_json_contracts_are_stable() {
    let temp = fixture_workspace();
    point_generated_rule_pack_at_local_polint(temp.path());

    let commands: Vec<Vec<&str>> = vec![
        vec!["inspect", "rule", "--format", "json"],
        vec!["test", "--format", "json"],
        vec!["facts", "list", "--format", "json"],
        vec![
            "facts",
            "sample",
            "--cap",
            "file_metrics",
            "--limit",
            "2",
            "--format",
            "json",
        ],
        vec!["unknowns", "--cap", "references", "--format", "json"],
        vec![
            "explain",
            "--rule",
            "custom/no-raw-colors",
            "--format",
            "json",
        ],
    ];

    for command in commands {
        let first = stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args(&command)
                .assert()
                .success(),
        );
        let second = stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args(&command)
                .assert()
                .success(),
        );
        assert_eq!(first, second, "{command:?} should be deterministic");
        let value: serde_json::Value = serde_json::from_str(&first)
            .unwrap_or_else(|error| panic!("{command:?} stdout was not JSON: {error}\n{first}"));
        // The rule-test and check reports moved to body version 2 together; the
        // inspect/facts/unknowns/explain surfaces are unchanged.
        let expected_version = if command.first() == Some(&"test") {
            2
        } else {
            1
        };
        assert_eq!(value["version"], expected_version, "{command:?}");
        assert_eq!(value["tool"]["name"], "polint", "{command:?}");
        assert!(value["schema"].as_str().is_some(), "{command:?}");

        for marker in [
            "polint.data_flow",
            "polint.evidence",
            "polint.refined_calls",
            "analysis_kernel",
            "output_hash",
            "/Users/",
        ] {
            assert!(
                !first.contains(marker),
                "{command:?} JSON leaked private marker `{marker}`:\n{first}"
            );
        }
    }
}

#[test]
fn inspect_rule_json_matches_schema_v1() {
    let temp = fixture_workspace();
    point_generated_rule_pack_at_local_polint(temp.path());

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(value["version"], 1);
    assert_eq!(value["tool"]["name"], "polint");
    assert_eq!(
        value["schema"],
        "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-rule-inspect-v1.json"
    );
}

#[test]
fn polint_test_json_matches_schema_v1() {
    let temp = fixture_workspace();
    point_generated_rule_pack_at_local_polint(temp.path());

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(value["version"], 2);
    assert_eq!(value["tool"]["name"], "polint");
    assert_eq!(
        value["schema"],
        "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-test-report-v1.json"
    );
}

/// Appends a unit test to the generated rule pack.
fn append_rule_pack_unit_test(root: &Path, body: &str) {
    let main_rs = root.join(".polint/rules/src/main.rs");
    let mut source = fs::read_to_string(&main_rs).unwrap();
    source.push_str(&format!(
        "\n#[cfg(test)]\nmod unit_probe {{\n    #[test]\n    fn probe() {{\n        {body}\n    }}\n}}\n"
    ));
    fs::write(main_rs, source).unwrap();
}

#[test]
fn test_unit_runs_rule_pack_tests_in_the_rule_host_target_dir() {
    let temp = fixture_workspace();
    point_generated_rule_pack_at_local_polint(temp.path());
    append_rule_pack_unit_test(
        temp.path(),
        r#"let exe = std::env::current_exe().unwrap();
        let expected = std::path::PathBuf::from(std::env::var("EXPECTED_RULE_HOST_OUTPUT").unwrap());
        assert!(exe.starts_with(&expected), "{} is not under {}", exe.display(), expected.display());"#,
    );

    // polint_cmd builds rule hosts with the dev profile, whose output directory
    // is `debug`.
    polint_cmd()
        .current_dir(temp.path())
        .env(
            "EXPECTED_RULE_HOST_OUTPUT",
            shared_rules_target_dir().join("debug"),
        )
        .args(["test", "--unit"])
        .assert()
        .success();
}

#[test]
fn test_unit_fails_when_a_rule_pack_test_fails() {
    let temp = fixture_workspace();
    point_generated_rule_pack_at_local_polint(temp.path());
    append_rule_pack_unit_test(temp.path(), r#"panic!("rule pack unit test failed");"#);

    polint_cmd()
        .current_dir(temp.path())
        .args(["test", "--unit"])
        .assert()
        .code(1);
}

#[test]
fn test_unit_rejects_fixture_only_flags() {
    polint_cmd()
        .args(["test", "--unit", "--format", "json"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("cannot be used with"));
}

#[test]
fn new_rule_generates_clean_and_violating_agent_fixtures() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "no-raw-colors"])
        .assert()
        .success();

    assert!(
        temp.path()
            .join(".polint/tests/rules/no_raw_colors/clean/polint-test.toml")
            .is_file()
    );
    assert!(
        temp.path()
            .join(".polint/tests/rules/no_raw_colors/violating/polint-test.toml")
            .is_file()
    );
}

#[test]
fn new_rule_review_scaffolds_review_kind_with_changed_files() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "generic", "db-migration-review", "--review"])
        .assert()
        .success();

    let module = fs::read_to_string(temp.path().join(".polint/rules/src/db_migration_review.rs"))
        .expect("review rule module should exist");
    assert!(
        module.contains("kind = \"review\""),
        "review scaffold must set kind = review: {module}"
    );
    assert!(
        module.contains("ChangedFiles<'_>"),
        "review scaffold must request the ChangedFiles fact view: {module}"
    );
    assert!(
        module.contains("changed.lines().first()"),
        "review scaffold must anchor diagnostics on a changed line: {module}"
    );

    let main_rs = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs"))
        .expect("main.rs should exist");
    assert!(
        main_rs.contains("db_migration_review::db_migration_review()")
            && main_rs.contains("polint::runner::run_cli"),
        "main.rs should register the review rule via run_cli: {main_rs}"
    );

    // Review rules are exercised via `polint review` against a diff, so no
    // static `polint check` fixtures are generated for them.
    assert!(
        !temp
            .path()
            .join(".polint/tests/rules/db_migration_review")
            .exists(),
        "review scaffold should not generate diff-independent check fixtures"
    );
}

#[test]
fn phase41_metric_query_helpers_external_rule() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/metric-helper", description = "Metric helper", severity = "warn")]
pub(crate) fn rule(ctx: &mut RuleCtx<'_>, files: FileMetrics<'_>, functions: FunctionMetrics<'_>, complexity: ComplexityMetrics<'_>) -> RuleResult {
    if let Some(file) = files.over_line_count(0).next() {
        ctx.warn(&Span::point(file.file, 1, 1), "file metric helper matched");
    }
    let _ = functions.over_byte_count(1).count();
    let _ = complexity.over_complexity(0).count();
    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "export function answer(): number { return 42; }\n",
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(diagnostics_for_rule(&json, "local/metric-helper").len(), 1);
}

#[test]
fn phase41_relationship_query_helpers_external_rule() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/relationship-helper", description = "Relationship helper", severity = "warn")]
pub(crate) fn rule(ctx: &mut RuleCtx<'_>, imports: ResolvedImports<'_>, graph: ModuleGraphFacts<'_>) -> RuleResult {
    for unresolved in imports.unresolved() {
        let _ = imports.by_specifier("./missing").count();
        let _ = imports.dynamic().count();
        let _ = imports.unsupported().count();
        let _ = graph.edges_from_file(unresolved.from_file).count();
        ctx.warn(&Span::point(unresolved.from_file, 1, 1), "relationship helper matched unresolved import");
    }
    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "import missing from './missing';\nexport const answer = missing;\n",
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostics_for_rule(&json, "local/relationship-helper").len(),
        1
    );
}

#[test]
fn phase41_symbol_reference_query_helpers_external_rule() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/symbol-helper", description = "Symbol helper", severity = "warn")]
pub(crate) fn rule(ctx: &mut RuleCtx<'_>, symbols: Symbols<'_>, references: References<'_>) -> RuleResult {
    let exported = symbols.exported_by_name("forbidden").collect::<Vec<_>>();
    let _ = symbols.by_kind(SymbolKind::Constant).count();
    for reference in references.to_any(exported.iter().copied()) {
        if reference.status == SymbolResolutionStatus::Resolved && !matches!(reference.precision, SymbolPrecision::Unsupported | SymbolPrecision::SetupMissing) {
            let Some(span) = reference.primary_span.as_ref() else { continue; };
            ctx.warn(span, "symbol helper matched forbidden reference");
        }
    }
    let _ = references.resolved().count();
    let _ = references.by_name("forbidden").count();
    let _ = references.unresolved_by_name("missing").count();
    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "export const forbidden = 1;\nexport const useIt = forbidden;\n",
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(diagnostics_for_rule(&json, "local/symbol-helper").len(), 1);
}

#[test]
fn phase55_preview_rule_syntax_compiles_and_executes_supported_views() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/policy-preview", description = "Policy preview syntax", severity = "warn")]
pub(crate) fn rule(
    ctx: &mut RuleCtx<'_>,
    events: Events<'_>,
    calls: Calls<'_>,
    control: ControlFlow<'_>,
    flow: DataFlow<'_>,
) -> RuleResult {
    let mut flow_query = FlowQuery::new(
        SourcePattern::secret_like(["token", "password", "apiKey"]),
        SinkPattern::logger(),
    );
    flow_query.barriers = BarrierPattern::call_any(["redact", "mask_secret"]);
    flow_query.minimum_precision = PolicyPrecision::Heuristic;
    flow_query.max_paths = 20;

    for violation in flow.forbidden(flow_query) {
        ctx.report(violation.diagnostic(
            ctx.rule_id(),
            "secret-like value reaches logging without redaction",
        ));
    }

    let _ = events.matching(EventPattern::call("handler"));
    let _ = calls.forbidden_reachable(ReachQuery::new(EventPattern::call("dangerous_exec")));
    let _ = control.missing_guard(GuardQuery::new(
        EventPattern::write_field("account.balance"),
        GuardPattern::call_any(["authorize", "require_admin"]),
    ));
    let mut cleanup_query = LifecycleQuery::new(
        EventPattern::call("begin_transaction"),
        EventPattern::call("rollback"),
    );
    cleanup_query.minimum_precision = PolicyPrecision::SetupAware;
    let _ = control.missing_cleanup(cleanup_query);

    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        r#"export function handler(token: string) {
  console.log(token);
}
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let diagnostics = diagnostics_for_rule(&json, "local/policy-preview");
    assert_eq!(
        diagnostics.len(),
        1,
        "preview rule should execute and report the secret-log data-flow policy: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"] == "secret-like value reaches logging without redaction"
                && diagnostic_has_evidence(diagnostic, "policy", "forbidden_flow")
                && diagnostic_has_evidence(diagnostic, "sink", "log")
                && diagnostic_has_evidence(diagnostic, "barrier_status", "uncovered")
        }),
        "missing data-flow diagnostic evidence: {json:#?}"
    );
    let capability_diagnostics = diagnostics_for_rule(&json, "polint/capability");
    for capability in ["events", "calls", "control_flow", "dataflow"] {
        assert!(
            capability_diagnostics.iter().all(|diagnostic| {
                !diagnostic_has_evidence(diagnostic, "rule", "local/policy-preview")
                    || !diagnostic_has_evidence(diagnostic, "capability", capability)
            }),
            "events/calls/control_flow should be supported by the analysis engine: {json:#?}"
        );
    }

    let manifest = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let rule = manifest["rules"]
        .as_array()
        .and_then(|rules| {
            rules
                .iter()
                .find(|rule| rule["rule_id"] == "local/policy-preview")
        })
        .unwrap_or_else(|| panic!("missing preview rule manifest row: {manifest:#?}"));
    let capabilities = rule["capabilities"]
        .as_array()
        .unwrap_or_else(|| panic!("rule capabilities should be an array: {rule:#?}"));
    let capability_names = capabilities
        .iter()
        .map(|capability| capability["name"].as_str().unwrap_or_default())
        .collect::<BTreeSet<_>>();
    for capability in ["events", "calls", "control_flow", "dataflow"] {
        assert!(
            capability_names.contains(capability),
            "preview rule manifest should include {capability}: {rule:#?}"
        );
    }
    let fact_views = rule["fact_views"]
        .as_array()
        .unwrap_or_else(|| panic!("rule fact_views should be an array: {rule:#?}"));
    for (view_type, capability) in [
        ("Events", "events"),
        ("Calls", "calls"),
        ("ControlFlow", "control_flow"),
        ("DataFlow", "dataflow"),
    ] {
        assert!(
            fact_views
                .iter()
                .any(|view| view["view_type"] == view_type && view["capability"] == capability),
            "preview fact view metadata should include {view_type}/{capability}: {rule:#?}"
        );
    }
}

#[test]
fn phase56_events_and_calls_rule_reports_json() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &temp.path().join("go.mod"),
        "module example.com/policyquery\n\ngo 1.22\n",
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/events-calls", description = "Events and calls", severity = "error")]
pub(crate) fn rule(
    ctx: &mut RuleCtx<'_>,
    events: Events<'_>,
    calls: Calls<'_>,
) -> RuleResult {
    for violation in events.matching(EventPattern::call("dangerous")) {
        ctx.report(violation.diagnostic(
            ctx.rule_id(),
            "dangerous call event matched",
        ));
    }

    let mut query = ReachQuery::new(EventPattern::call("dangerous"));
    query.roots = vec![EventPattern::call("main")];
    query.max_depth = 4;
    query.max_paths = 4;
    query.minimum_precision = PolicyPrecision::Conservative;
    query.minimum_confidence = PolicyConfidence::Low;

    for violation in calls.forbidden_reachable(query) {
        ctx.report(violation.diagnostic(
            ctx.rule_id(),
            "dangerous call is reachable from main",
        ));
    }

    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/main.go"),
        r#"package main

func main() {
	handler()
}

func handler() {
	dangerous()
}

func dangerous() {}
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let diagnostics = diagnostics_for_rule(&json, "local/events-calls");
    assert_eq!(
        diagnostics.len(),
        2,
        "expected event and reach diagnostics: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"] == "dangerous call event matched"
                && diagnostic_has_evidence(
                    diagnostic,
                    "target",
                    "example.com/policyquery/src.dangerous",
                )
                // The typed Go frontend resolves a call of a package function exactly.
                && diagnostic_has_evidence(diagnostic, "policy_precision", "exact")
        }),
        "missing event diagnostic evidence: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"] == "dangerous call is reachable from main"
                && diagnostic_has_evidence(diagnostic, "root", "main")
                && diagnostic_has_evidence(
                    diagnostic,
                    "target",
                    "example.com/policyquery/src.dangerous",
                )
                && diagnostic_has_evidence(diagnostic, "confidence", "high")
        }),
        "missing reachable-call diagnostic evidence: {json:#?}"
    );
    assert!(
        diagnostics_for_rule(&json, "polint/capability")
            .iter()
            .all(|diagnostic| {
                !diagnostic_has_evidence(diagnostic, "capability", "events")
                    && !diagnostic_has_evidence(diagnostic, "capability", "calls")
            }),
        "events/calls should execute without capability diagnostics: {json:#?}"
    );
}

#[test]
fn phase57_control_flow_rule_reports_json() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &temp.path().join("go.mod"),
        "module example.com/controlflowquery\n\ngo 1.22\n",
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/control-flow", description = "Control-flow", severity = "error")]
pub(crate) fn rule(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>) -> RuleResult {
    let mut guard = GuardQuery::new(
        EventPattern::call("dangerous"),
        GuardPattern::call_any(["authorize"]),
    );
    guard.max_paths = 4;

    for violation in control.missing_guard(guard) {
        ctx.report(violation.diagnostic(
            ctx.rule_id(),
            "dangerous call requires authorization first",
        ));
    }

    let mut cleanup = LifecycleQuery::new(
        EventPattern::call("Begin"),
        EventPattern::call("Rollback"),
    );
    cleanup.max_paths = 4;

    for violation in control.missing_cleanup(cleanup) {
        ctx.report(violation.diagnostic(
            ctx.rule_id(),
            "transaction begin requires cleanup",
        ));
    }

    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/main.go"),
        r#"package main

func main() {
	handler()
}

func handler() {
	dangerous()
	authorize()
	tx := Begin()
	_ = tx
}

type Tx struct{}

func dangerous() {}
func authorize() {}
func Begin() *Tx { return &Tx{} }
func Rollback() {}
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let diagnostics = diagnostics_for_rule(&json, "local/control-flow");
    assert_eq!(
        diagnostics.len(),
        2,
        "expected guard and cleanup diagnostics: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"] == "dangerous call requires authorization first"
                && diagnostic_has_evidence(diagnostic, "policy", "missing_guard")
                && diagnostic_has_evidence(diagnostic, "required_guard", "authorize")
                && diagnostic_has_evidence(diagnostic, "control_scope", "same_function")
                && diagnostic_has_evidence(diagnostic, "policy_precision", "conservative")
        }),
        "missing guard diagnostic evidence: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"] == "transaction begin requires cleanup"
                && diagnostic_has_evidence(diagnostic, "policy", "missing_cleanup")
                && diagnostic_has_evidence(diagnostic, "required_cleanup", "Rollback")
                && diagnostic_has_evidence(diagnostic, "control_scope", "same_function")
        }),
        "missing cleanup diagnostic evidence: {json:#?}"
    );
    assert!(
        diagnostics_for_rule(&json, "polint/capability")
            .iter()
            .all(|diagnostic| {
                !diagnostic_has_evidence(diagnostic, "capability", "control_flow")
            }),
        "control_flow should execute without capability diagnostics: {json:#?}"
    );
}

#[test]
fn phase58_data_flow_rule_reports_json() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/data-flow", description = "Data-flow", severity = "error")]
pub(crate) fn rule(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let mut query = FlowQuery::new(
        SourcePattern::secret_like(["token", "password"]),
        SinkPattern::logger(),
    );
    query.barriers = BarrierPattern::call_any(["redact", "mask_secret"]);
    query.max_depth = 8;
    query.minimum_precision = PolicyPrecision::Heuristic;
    query.max_paths = 4;

    for violation in flow.forbidden(query) {
        ctx.report(violation.diagnostic(
            ctx.rule_id(),
            "secret-like value reaches logging without redaction",
        ));
    }

    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        r#"export function handler(token: string) {
  console.log(token);
}
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let diagnostics = diagnostics_for_rule(&json, "local/data-flow");
    assert_eq!(
        diagnostics.len(),
        1,
        "expected one data-flow diagnostic: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"] == "secret-like value reaches logging without redaction"
                && diagnostic_has_evidence(diagnostic, "policy", "forbidden_flow")
                && diagnostic_has_evidence(diagnostic, "source", "token")
                && diagnostic_has_evidence(diagnostic, "sink", "log")
                && diagnostic_has_evidence(diagnostic, "required_barrier", "redact,mask_secret")
                && diagnostic_has_evidence(diagnostic, "barrier_status", "uncovered")
                && diagnostic_has_evidence(diagnostic, "path_status", "found")
        }),
        "missing data-flow diagnostic evidence: {json:#?}"
    );
    assert!(
        diagnostics_for_rule(&json, "polint/capability")
            .iter()
            .all(|diagnostic| { !diagnostic_has_evidence(diagnostic, "capability", "dataflow") }),
        "dataflow should execute without capability diagnostics: {json:#?}"
    );
}

#[test]
fn phase61_policy_query_docs_cover_preview_contract() {
    let policy = fs::read_to_string(repo_root().join("docs/facts/policy-queries.md")).unwrap();
    for required in [
        "The public style has one shape",
        "Events<'_>",
        "Calls<'_>",
        "ControlFlow<'_>",
        "DataFlow<'_>",
        "ReachQuery::new",
        "GuardQuery::new",
        "LifecycleQuery::new",
        "FlowQuery::new",
        "EventPattern::call",
        "SourcePattern::http_request",
        "SourcePattern::secret_like",
        "SinkPattern::logger",
        "BarrierPattern::call_any",
        "policy_query_version",
        "query_digest",
        "policy_status",
        "policy_precision",
        "budget_exceeded",
        "unknowns --cap events|calls|control_flow|dataflow",
        "request-to-shell",
        "unsafe-deserialization",
        "not built-in rules enabled",
    ] {
        assert!(
            policy.contains(required),
            "missing `{required}` in policy docs"
        );
    }

    for page in [
        "docs/facts/README.md",
        "docs/facts/events.md",
        "docs/facts/calls.md",
        "docs/facts/control-flow.md",
        "docs/facts/data-flow.md",
        "docs/facts/evidence.md",
        "docs/facts/capability-plans.md",
    ] {
        let source = fs::read_to_string(repo_root().join(page)).unwrap();
        assert!(
            source.contains("policy-queries.md"),
            "{page} should link the shared policy query reference"
        );
    }
}

#[test]
fn phase61_policy_preview_external_sdk_matrix() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &temp.path().join("go.mod"),
        "module example.com/policyquerymatrix\n\ngo 1.22\n",
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/policy-matrix", description = "Policy matrix", severity = "error")]
pub(crate) fn rule(
    ctx: &mut RuleCtx<'_>,
    events: Events<'_>,
    calls: Calls<'_>,
    control: ControlFlow<'_>,
    flow: DataFlow<'_>,
) -> RuleResult {
    for violation in events.matching(EventPattern::call("dangerous")) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "dangerous call event matched"));
    }

    let mut reach = ReachQuery::new(EventPattern::call("dangerous"));
    reach.roots = vec![EventPattern::call("main")];
    reach.max_depth = 4;
    reach.max_paths = 4;

    for violation in calls.forbidden_reachable(reach) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "dangerous call is reachable from main"));
    }

    let mut guard = GuardQuery::new(
        EventPattern::call("writeBalance"),
        GuardPattern::call_any(["authorize"]),
    );
    guard.max_paths = 4;

    for violation in control.missing_guard(guard) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "writeBalance requires authorization first"));
    }

    let mut cleanup = LifecycleQuery::new(
        EventPattern::call("Begin"),
        EventPattern::call("Rollback"),
    );
    cleanup.max_paths = 4;

    for violation in control.missing_cleanup(cleanup) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "transaction begin requires cleanup"));
    }

    let mut flow_query = FlowQuery::new(
        SourcePattern::secret_like(["token"]),
        SinkPattern::logger(),
    );
    flow_query.barriers = BarrierPattern::call_any(["redact"]);
    flow_query.minimum_precision = PolicyPrecision::Heuristic;
    flow_query.max_paths = 4;

    for violation in flow.forbidden(flow_query) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "secret token reaches logs"));
    }

    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/main.go"),
        r#"package main

func main() {
	handler()
}

func handler() {
	dangerous()
	writeBalance()
	tx := Begin()
	_ = tx
}

func dangerous() {}
func writeBalance() {}
func authorize() {}
func Begin() *Tx { return &Tx{} }
func Rollback() {}

type Tx struct{}
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        r#"export function handler(token: string) {
  console.log(token);
}
"#,
    );

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/rule.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    for forbidden in [
        "polint::core",
        "crate::core",
        "Capabilities::new(",
        "impl Rule",
    ] {
        assert!(
            !source.contains(forbidden),
            "external policy rule leaked forbidden API `{forbidden}`:\n{source}"
        );
    }

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let diagnostics = diagnostics_for_rule(&json, "local/policy-matrix");
    assert_eq!(
        diagnostics.len(),
        5,
        "expected one result per query: {json:#?}"
    );
    for (message, query) in [
        ("dangerous call event matched", "events.matching"),
        (
            "dangerous call is reachable from main",
            "calls.forbidden_reachable",
        ),
        (
            "writeBalance requires authorization first",
            "control_flow.missing_guard",
        ),
        (
            "transaction begin requires cleanup",
            "control_flow.missing_cleanup",
        ),
        ("secret token reaches logs", "data_flow.forbidden"),
    ] {
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["message"] == message
                    && diagnostic_has_evidence(diagnostic, "policy_query", query)
                    && diagnostic_has_evidence(diagnostic, "policy_query_version", "")
                    && diagnostic_has_evidence(diagnostic, "query_digest", "")
                    && diagnostic_has_evidence(diagnostic, "policy_status", "")
                    && diagnostic_has_evidence(diagnostic, "policy_precision", "")
            }),
            "missing `{message}` / `{query}` diagnostic: {json:#?}"
        );
    }
    assert!(
        diagnostics_for_rule(&json, "polint/capability").is_empty(),
        "supported preview policy views should not emit capability diagnostics: {json:#?}"
    );
}

#[test]
fn check_help_guides_ai_agents_to_compact_output() {
    let help = polint_help(&["check", "--help"]);

    assert!(help.contains("ai-friendly"), "{help}");
    assert!(
        help.contains(".polint/output/"),
        "check help should mention saved AI-friendly output path: {help}"
    );
}

#[test]
fn jobs_flag_is_documented_on_public_help() {
    let top = polint_help(&["--help"]);
    let check = polint_help(&["check", "--help"]);
    for help in [&top, &check] {
        assert!(help.contains("--jobs"), "{help}");
        assert!(help.contains("80%"), "{help}");
        assert!(
            help.contains("0") && help.to_lowercase().contains("every available cpu"),
            "{help}"
        );
    }
}

#[test]
fn jobs_flag_rejects_invalid_values() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**\"]\nexclude = []\n",
    );
    write_file(&temp.path().join("src/app.ts"), "export const n = 1;\n");

    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--jobs", "max", "--fail-on", "none"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid --jobs value"));

    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--jobs", "101%", "--fail-on", "none"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("percentage"));
}

#[test]
fn jobs_env_rejects_invalid_values() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**\"]\nexclude = []\n",
    );
    write_file(&temp.path().join("src/app.ts"), "export const n = 1;\n");

    polint_cmd()
        .current_dir(temp.path())
        .env("POLINT_JOBS", "nope")
        .args(["check", "--fail-on", "none"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("POLINT_JOBS"));
}

#[test]
fn jobs_flag_does_not_change_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**\"]\nexclude = []\n",
    );
    write_file(&temp.path().join("src/app.ts"), "export const n = 1;\n");

    let run = |jobs: &str| {
        output_string(
            polint_cmd()
                .current_dir(temp.path())
                .args([
                    "check",
                    "--jobs",
                    jobs,
                    "--format",
                    "json",
                    "--fail-on",
                    "none",
                ])
                .assert()
                .success(),
        )
    };

    let one = run("1");
    let all = run("0");
    let percent = run("80%");
    assert_eq!(one, all);
    assert_eq!(one, percent);
}

#[test]
fn phase33_internals_do_not_leak_from_real_public_cli_surfaces() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "export function answer(): number { return 42; }\n",
    );

    let surfaces = vec![
        (
            "polint check --format json",
            output_string(
                polint_cmd()
                    .current_dir(temp.path())
                    .args(["check", "--format", "json", "--fail-on", "none"])
                    .assert()
                    .success(),
            ),
        ),
        ("polint check --help", polint_help(&["check", "--help"])),
        (
            "polint inspect rule --format json",
            output_string(
                polint_cmd()
                    .current_dir(temp.path())
                    .args(["inspect", "rule", "--format", "json"])
                    .assert()
                    .success(),
            ),
        ),
        (
            "polint test --format json",
            output_string(
                polint_cmd()
                    .current_dir(temp.path())
                    .args(["test", "--format", "json"])
                    .assert()
                    .success(),
            ),
        ),
    ];

    for (surface, output) in surfaces {
        assert_no_phase33_internal_markers(surface, &output);
    }
}

#[test]
fn extension_no_leak() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "export function answer(): number { return 42; }\n",
    );

    let check_json = output_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let help = polint_help(&["check", "--help"]);
    let mut public_sources = String::new();
    for path in [
        repo_root().join("crates/polint/src/lib.rs"),
        repo_root().join("crates/polint/src/sdk"),
        repo_root().join("crates/polint/src/runner"),
        repo_root().join("README.md"),
        repo_root().join("docs/API-VISIBILITY-PLAN.md"),
    ] {
        public_sources.push_str(&public_surface_text(&path));
    }

    for (surface, output) in [
        ("polint check --format json", check_json.as_str()),
        ("polint check --help", help.as_str()),
        ("public source/docs", public_sources.as_str()),
    ] {
        for marker in [
            "polint-extension-handshake-v1",
            "polint-extension-provider-run-v1",
            "ExtensionProviderRunResponse",
            "extension.real_sink_active",
        ] {
            assert!(
                !output.contains(marker),
                "public surface {surface} leaked extension internal marker `{marker}`:\n{output}"
            );
        }
    }
}

#[test]
fn evidence_public_no_leak() {
    let temp = tempfile::tempdir().unwrap();
    write_evidence_no_leak_rule_repo(temp.path());

    let public_json = output_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let public_json_value: serde_json::Value = serde_json::from_str(&public_json)
        .unwrap_or_else(|error| panic!("check JSON should parse: {error}\n{public_json}"));
    assert_eq!(
        public_json_value["schema"],
        "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-report-v1.json"
    );
    let probe = diagnostics_for_rule(&public_json_value, "local/evidence-leak-probe");
    assert_eq!(probe.len(), 1, "{public_json_value:#?}");
    assert!(
        diagnostic_has_evidence(probe[0], "evidence_status", "partial"),
        "no-leak fixture must exercise diagnostic output with structured evidence rows: {probe:#?}"
    );
    let public_report: polint::sdk::prelude::PolintReport = serde_json::from_str(&public_json)
        .unwrap_or_else(|error| panic!("public check report should match SDK schema: {error}"));

    let ai_friendly = output_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "ai-friendly", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let sarif = output_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "sarif", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let help = polint_help(&["check", "--help"]);

    let public_sources = [
        repo_root().join("crates/polint/src/sdk/mod.rs"),
        repo_root().join("crates/polint/src/sdk/facts.rs"),
        repo_root().join("crates/polint/src/runner/mod.rs"),
        repo_root().join("README.md"),
        repo_root().join("docs/facts/evidence.md"),
    ]
    .into_iter()
    .map(|path| fs::read_to_string(path).unwrap())
    .collect::<Vec<_>>()
    .join("\n");

    for (surface, output) in [
        ("check json", public_json.as_str()),
        ("ai-friendly", ai_friendly.as_str()),
        ("sarif", sarif.as_str()),
        ("check help", help.as_str()),
        ("public docs/sdk/runner", public_sources.as_str()),
    ] {
        assert_no_evidence_internal_markers(surface, output);
    }
    assert!(
        public_sources.contains("Evidence is not a public SDK fact view"),
        "evidence docs must state public SDK limits"
    );
    assert_eq!(
        public_report.diagnostics.len(),
        1,
        "schema-validated public report should retain the evidence diagnostic"
    );
}

fn write_evidence_no_leak_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/evidence-leak-probe",
    description = "Emit evidence-shaped public diagnostic output.",
    severity = "warn"
)]
fn evidence_leak_probe(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for literal in literals.iter() {
        if literal.value.contains("LEAK_PROBE") {
            ctx.report(
                Diagnostic::warning(
                    rule_id.clone(),
                    ctx.file_path(literal.file),
                    literal.span.diagnostic_range(),
                    "Evidence leak probe diagnostic.",
                )
                .with_evidence("evidence_status", "partial")
                .with_evidence("evidence_precision", "setup_aware")
                .with_evidence("evidence_path", "source>sink"),
            );
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![evidence_leak_probe()])
}
"#,
    );
    write_file(
        &root.join("src/app.ts"),
        r#"export const probe = "LEAK_PROBE";
"#,
    );
}

fn assert_no_evidence_internal_markers(surface: &str, output: &str) {
    for marker in [
        "analysis::evidence",
        "EvidenceStore",
        "EvidenceNodeFact",
        "EvidenceEdgeFact",
        "ExtensionEvidenceCandidateFact",
        "ExtensionEvidenceMergeFact",
        "polint::sdk::facts::Evidence",
        "pub mod evidence",
        "polint.evidence",
        "/Users/",
    ] {
        assert!(
            !output.contains(marker),
            "public surface {surface} leaked evidence internal marker `{marker}`:\n{output}"
        );
    }
}

fn output_string(assert: Assert) -> String {
    let output = assert.get_output();
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout should be valid UTF-8");
    let stderr = String::from_utf8(output.stderr.clone()).expect("stderr should be valid UTF-8");
    format!("{stdout}\n{stderr}")
}

fn assert_no_phase33_internal_markers(surface: &str, output: &str) {
    for marker in [
        "demand_query",
        "DemandQuery",
        "scc_schedule",
        "SccSchedule",
        "SccClosure",
        "scc_closure",
        "quarantine",
        "QuarantineStore",
        "QuarantineEntry",
        "quarantine_policy",
        "backdating",
        "backdated",
        "interprocedural_closure",
        "SccClosureResult",
        "SccClosureConfig",
        "DemandQueryEngine",
        "DemandQueryTrace",
        "DemandQueryTraceEntry",
        "DemandQueryResult",
        "is_quarantined",
        "reinstate",
    ] {
        assert!(
            !output.contains(marker),
            "{surface} leaked internal implementation marker `{marker}`:\n{output}"
        );
    }
}

#[test]
fn inspect_rule_manifest_json_is_stable_for_local_rules() {
    let temp = tempfile::tempdir().unwrap();
    write_inspect_rule_repo(temp.path());

    let run_inspect = || {
        stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args(["inspect", "rule", "--format", "json"])
                .assert()
                .success(),
        )
    };
    let first = run_inspect();
    let second = run_inspect();

    assert_eq!(
        first, second,
        "inspect JSON should be byte-identical across repeated runs"
    );

    let value: serde_json::Value = serde_json::from_str(&first)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{first}"));
    assert_eq!(value["version"], 1);
    assert_eq!(
        value["schema"],
        "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-rule-inspect-v1.json"
    );
    assert_eq!(value["tool"]["name"], "polint");

    let rules = value["rules"]
        .as_array()
        .unwrap_or_else(|| panic!("inspect rules should be an array: {value:#?}"));
    assert_eq!(rules.len(), 1, "expected one inspected rule: {first}");
    let rule = &rules[0];
    assert_eq!(rule["rule_id"], "local/inspect-probe");
    assert_eq!(rule["host_path"], ".polint/rules/Cargo.toml");
    assert_eq!(rule["description"], "Inspect manifest probe.");

    let fact_views = rule["fact_views"]
        .as_array()
        .unwrap_or_else(|| panic!("fact_views should be an array: {rule:#?}"));
    let fact_view_names = fact_views
        .iter()
        .map(|view| view["view_type"].as_str().unwrap_or_default())
        .collect::<BTreeSet<_>>();
    assert!(fact_view_names.contains("Imports"));
    assert!(fact_view_names.contains("StringLiterals"));
    assert!(fact_views.iter().any(|view| {
        view["canonical_path"] == "polint::sdk::facts::Imports<'_>"
            && view["capability"] == "imports"
            && view["parameter_name"] == "imports"
    }));

    let capabilities = rule["capabilities"]
        .as_array()
        .unwrap_or_else(|| panic!("capabilities should be an array: {rule:#?}"));
    let capability_names = capabilities
        .iter()
        .map(|capability| capability["name"].as_str().unwrap_or_default())
        .collect::<BTreeSet<_>>();
    assert!(capability_names.contains("imports"));
    assert!(capability_names.contains("string_literals"));

    assert_eq!(
        rule["capability_support"][0]["status"], "supported",
        "supported capability rows should be public strings: {rule:#?}"
    );

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("polint::runner::run_cli"));
    for forbidden in [
        concat!("polint::", "core"),
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !source.contains(forbidden),
            "inspect fixture must use only the public rule-authoring API `{forbidden}`:\n{source}"
        );
    }

    for marker in [
        "AnalysisKernel",
        "LayerCache",
        "ProviderOutputMeta",
        "KernelRunReport",
        "InputSnapshot",
        "source_text",
        "temp_root",
    ] {
        assert!(
            !first.contains(marker),
            "inspect JSON must not leak internal marker `{marker}`:\n{first}"
        );
    }
    let temp_path_marker = temp.path().to_string_lossy().to_string();
    assert!(
        !first.contains(&temp_path_marker),
        "inspect JSON must not leak temp root `{temp_path_marker}`:\n{first}"
    );
}

fn write_inspect_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/inspect-probe",
    description = "Inspect manifest probe.",
    severity = "warn"
)]
fn inspect_probe(
    _ctx: &mut RuleCtx<'_>,
    imports: Imports<'_>,
    literals: StringLiterals<'_>,
) -> RuleResult {
    let _counts = (imports.iter().count(), literals.iter().count());
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![inspect_probe()])
}
"#,
    );
    write_file(
        &root.join("src/app.ts"),
        r#"import value from "./value";
export const answer = `${value}`;
"#,
    );
}

#[test]
fn polint_test_runs_temp_repo_fixtures() {
    let temp = tempfile::tempdir().unwrap();
    write_polint_test_rule_repo(temp.path(), "design token");

    let pass_stdout = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let pass_report: serde_json::Value = serde_json::from_str(&pass_stdout)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{pass_stdout}"));
    assert_eq!(pass_report["summary"]["total"], 1);
    assert_eq!(pass_report["summary"]["failed"], 0);
    assert_eq!(pass_report["cases"][0]["rule"], "local/no-raw-colors");
    assert_eq!(pass_report["cases"][0]["case"], "basic");
    assert_eq!(pass_report["cases"][0]["status"], "passed");

    assert_rule_test_json_is_public(&pass_stdout, temp.path());

    write_polint_test_rule_repo(temp.path(), "does not match");
    let fail_stdout = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .failure(),
    );
    let fail_report: serde_json::Value = serde_json::from_str(&fail_stdout)
        .unwrap_or_else(|error| panic!("stdout was not failing test JSON: {error}\n{fail_stdout}"));
    assert_eq!(fail_report["summary"]["total"], 1);
    assert_eq!(fail_report["summary"]["failed"], 1);
    assert_eq!(fail_report["cases"][0]["status"], "failed");
    assert!(
        fail_report["cases"][0]["failures"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("was not observed"),
        "failing report should explain mismatch: {fail_stdout}"
    );

    assert_rule_test_json_is_public(&fail_stdout, temp.path());

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("polint::runner::run_cli"));
    for forbidden in [
        concat!("polint::", "core"),
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !source.contains(forbidden),
            "test fixture rule must use only public authoring API `{forbidden}`:\n{source}"
        );
    }
}

/// `polint test` starts a thin-SDK host through `cargo run`, and the host
/// hands its check back to the engine that started it, not to another
/// `polint` found first on `PATH`.
#[cfg(unix)]
#[test]
fn polint_test_runs_a_thin_sdk_pack_through_the_engine_that_started_it() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    write_polint_test_rule_repo(temp.path(), "design token");
    let manifest = temp.path().join(".polint/rules/Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(
        text.contains("default-features = false") && text.contains(r#"features = ["sdk"]"#),
        "the pack depends on the thin SDK:\n{text}"
    );

    // An older `polint` first on `PATH`, which cannot run a thin host.
    let stand_in = tempfile::tempdir().unwrap();
    let old_polint = stand_in.path().join("polint");
    write_file(
        &old_polint,
        "#!/bin/sh\necho '{\"diagnostics\":[]}'\nexit 0\n",
    );
    fs::set_permissions(&old_polint, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(stand_in.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();

    let stdout = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .env("PATH", path)
            .env_remove("POLINT_ENGINE_BIN")
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let report: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{stdout}"));
    assert_eq!(report["summary"]["total"], 1, "{stdout}");
    assert_eq!(report["summary"]["failed"], 0, "{stdout}");
}

fn assert_rule_test_json_is_public(json: &str, root: &Path) {
    for marker in [
        "AnalysisDb",
        "KernelRunReport",
        "ProviderOutputMeta",
        "POLINT_RULES_TARGET_DIR",
        "rules-target",
        ".polint/cache",
        "tempdir",
        "source_text",
    ] {
        assert!(
            !json.contains(marker),
            "polint test JSON must not leak `{marker}`:\n{json}"
        );
    }
    let root_marker = root.to_string_lossy().to_string();
    assert!(
        !json.contains(&root_marker),
        "polint test JSON must not leak fixture repo root `{root_marker}`:\n{json}"
    );
}

fn write_polint_test_rule_repo(root: &Path, message_contains: &str) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r##"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/no-raw-colors",
    description = "Reject raw color literals.",
    severity = "warn"
)]
fn no_raw_colors(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for literal in literals.iter() {
        if literal.value.contains("#") {
            let file = ctx.file_path(literal.file);
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                file,
                literal.span.diagnostic_range(),
                "Use a design token instead of raw color literal.",
            ));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![no_raw_colors()])
}
"##,
    );
    write_file(
        &root.join(".polint/tests/rules/no_raw_colors/basic/polint-test.toml"),
        &format!(
            r#"
rule = "local/no-raw-colors"
paths = ["src/**"]

[[expect.diagnostic]]
rule_id = "local/no-raw-colors"
file = "src/example.ts"
severity = "warn"
message_contains = "{message_contains}"
"#
        ),
    );
    write_file(
        &root.join(".polint/tests/rules/no_raw_colors/basic/src/example.ts"),
        r##"export const color = "#ff00aa";
"##,
    );
}

#[test]
fn new_rule_generates_fixture_that_inspect_and_test_can_run() {
    let temp = tempfile::tempdir().unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "no-raw-colors"])
        .assert()
        .success();
    point_generated_rule_pack_at_local_polint(temp.path());

    let rule_path = temp.path().join(".polint/rules/src/no_raw_colors.rs");
    let fixture_manifest = temp
        .path()
        .join(".polint/tests/rules/no_raw_colors/violating/polint-test.toml");
    let fixture_source = temp
        .path()
        .join(".polint/tests/rules/no_raw_colors/violating/src/example.ts");
    let clean_manifest = temp
        .path()
        .join(".polint/tests/rules/no_raw_colors/clean/polint-test.toml");
    assert!(rule_path.is_file());
    assert!(fixture_manifest.is_file());
    assert!(fixture_source.is_file());
    assert!(clean_manifest.is_file());

    let generated_rule = fs::read_to_string(&rule_path).unwrap();
    assert!(generated_rule.contains("use polint::sdk::prelude::*;"));
    assert!(generated_rule.contains("#[polint::rule("));
    for forbidden in [
        concat!("polint::", "core"),
        "Capabilities::new(",
        "impl Rule",
        "analysis_kernel",
        "go::",
        "ts::",
    ] {
        assert!(
            !generated_rule.contains(forbidden),
            "generated source must not expose `{forbidden}`:\n{generated_rule}"
        );
    }

    let fixture = fs::read_to_string(&fixture_manifest).unwrap();
    assert!(fixture.contains(r#"rule = "custom/no-raw-colors""#));
    assert!(fixture.contains(r#"paths = ["src/**"]"#));
    assert!(fixture.contains("[expect]"));
    assert!(fixture.contains("[[expect.diagnostic]]"));
    assert!(fixture.contains("message_contains"));

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("inspect stdout was not JSON: {error}\n{inspect_json}"));
    assert_eq!(inspect["rules"][0]["rule_id"], "custom/no-raw-colors");

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("test stdout was not JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["total"], 2);
    assert_eq!(test_report["summary"]["failed"], 0);

    write_file(
        &rule_path,
        r##"use polint::sdk::prelude::*;

#[polint::rule(
    id = "custom/no-raw-colors",
    description = "Project-specific policy: no-raw-colors.",
    severity = "warn"
)]
pub(crate) fn no_raw_colors(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for literal in literals.iter() {
        if literal.value.contains("#") {
            let file = ctx.file_path(literal.file);
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                file,
                literal.span.diagnostic_range(),
                "Project-specific policy violation.",
            ));
        }
    }
    Ok(())
}
"##,
    );
    write_file(
        &temp.path().join("src/example.ts"),
        r##"export const color = "#ff00aa";
"##,
    );

    let check = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let diagnostics = diagnostics_for_rule(&check, "custom/no-raw-colors");
    assert_eq!(diagnostics.len(), 1, "{check:#?}");
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Project-specific policy violation")
    );
}

#[test]
fn inspect_and_test_schema_files_are_valid_json() {
    for (schema, version) in [
        ("docs/schemas/polint-rule-inspect-v1.json", 1u64),
        // The test-report schema moved to version 2 when the report gained
        // provider rows; the inspect schema is still on version 1.
        ("docs/schemas/polint-test-report-v1.json", 2u64),
    ] {
        let raw = fs::read_to_string(repo_root().join(schema)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("{schema} is not valid JSON: {error}"));
        assert_eq!(value["properties"]["version"]["const"], version);
        assert!(value["properties"]["schema"].is_object());
    }
}

#[test]
fn eval_harness_stays_internal() {
    let temp = tempfile::tempdir().unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .arg("eval")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand 'eval'"));

    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        r#"export const answer = 42;
"#,
    );

    let run_check = || {
        stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
    };
    let first = run_check();
    let second = run_check();

    assert_eq!(
        first, second,
        "public check JSON should stay byte-identical across repeated runs"
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&first)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{first}"));
    assert!(
        report.diagnostics.is_empty(),
        "minimal public TS check should not emit diagnostics: {report:#?}"
    );

    for marker in INTERNAL_EVAL_PUBLIC_MARKERS {
        assert!(
            !first.contains(marker),
            "public check JSON must not leak internal eval marker `{marker}`:\n{first}"
        );
    }

    assert_eval_module_is_crate_private();
    assert_eval_internals_are_absent_from_public_surfaces();
}

const INTERNAL_EVAL_PUBLIC_MARKERS: &[&str] = &[
    "polint-eval-internal-1",
    "ExpectedItem",
    "ObservedItem",
    "MetricSummary",
    "output_hash",
    "provider_order.0",
    "extension.synthetic_rejected_fact",
];

fn assert_eval_module_is_crate_private() {
    let lib_rs_path = repo_root().join("crates/polint/src/lib.rs");
    let lib_rs = fs::read_to_string(&lib_rs_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", lib_rs_path.display()));

    assert!(
        lib_rs.contains("#[cfg(all(test, feature = \"eval\"))]"),
        "eval module should stay test-only and opt-in:\n{lib_rs}"
    );
    assert!(
        lib_rs.contains("#[path = \"../../polint-eval/src/harness/mod.rs\"]"),
        "eval harness sources should live in polint-eval:\n{lib_rs}"
    );
    assert!(
        lib_rs.contains("pub(crate) mod eval;"),
        "eval module should stay crate-private:\n{lib_rs}"
    );
    assert!(
        !lib_rs.contains("pub mod eval"),
        "eval module must not be promoted as a public crate-root module:\n{lib_rs}"
    );
}

fn assert_eval_internals_are_absent_from_public_surfaces() {
    let root = repo_root();
    let mut public_surface = String::new();
    for path in [
        root.join("crates/polint/src/cli/mod.rs"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
    ] {
        public_surface.push_str(&source_tree_text(&path));
    }

    for marker in [
        "eval::",
        "pub use crate::eval",
        "pub mod eval",
        "polint-eval-internal-1",
        "ExpectedItem",
        "ObservedItem",
        "MetricSummary",
        "output_hash",
    ] {
        assert!(
            !public_surface.contains(marker),
            "public CLI/SDK/runner surface must not expose eval marker `{marker}`"
        );
    }
}

#[test]
fn input_snapshots_stay_internal() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []
"#,
    );
    write_file(
        &temp.path().join("src/app.ts"),
        "export const amount = 42;\n",
    );

    let run_check = || {
        stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
    };
    let first = run_check();
    let second = run_check();

    assert_eq!(
        first, second,
        "public check JSON should stay byte-identical across repeated runs"
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&first)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{first}"));
    assert!(
        report.diagnostics.is_empty(),
        "minimal public TS check should not emit diagnostics: {report:#?}"
    );
    assert_input_snapshot_vocabulary_is_internal(&first);
}

fn assert_input_snapshot_vocabulary_is_internal(public_json: &str) {
    for marker in INTERNAL_INPUT_SNAPSHOT_PUBLIC_MARKERS {
        assert!(
            !public_json.contains(marker),
            "public check JSON must not leak internal snapshot/cache marker `{marker}`:\n{public_json}"
        );
    }
    assert_analysis_kernel_module_is_crate_private();
    assert_incremental_vocabulary_absent_from_public_surfaces();
}

const INTERNAL_INPUT_SNAPSHOT_PUBLIC_MARKERS: &[&str] = &[
    "InputSnapshot",
    "LayerKey",
    "QueryKey",
    "SummaryKey",
    "DiagnosticKey",
    "ProviderOutputMeta",
    "CacheStats",
    "KernelRunReport",
    "snapshot.schema_version",
    "provider_output.polint",
    "layer_key.polint",
    "polint-input-snapshot-1",
    "go.tool_invocation",
    "ts_js.tool_invocation",
];

fn assert_analysis_kernel_module_is_crate_private() {
    let lib_rs_path = repo_root().join("crates/polint/src/lib.rs");
    let lib_rs = fs::read_to_string(&lib_rs_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", lib_rs_path.display()));

    assert!(
        lib_rs.contains("pub(crate) mod analysis_kernel;"),
        "analysis_kernel module should stay crate-private:\n{lib_rs}"
    );
    assert!(
        !lib_rs.contains("pub mod analysis_kernel"),
        "analysis_kernel must not be promoted as a public crate-root module:\n{lib_rs}"
    );
}

fn assert_incremental_vocabulary_absent_from_public_surfaces() {
    let root = repo_root();
    let mut public_surface = String::new();
    for path in [
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&source_tree_text(&path));
    }

    for marker in [
        "analysis_kernel::incremental",
        "InputSnapshot",
        "LayerKey",
        "QueryKey",
        "SummaryKey",
        "DiagnosticKey",
        "ProviderOutputMeta",
        "CacheStats",
        "KernelRunReport",
    ] {
        assert!(
            !public_surface.contains(marker),
            "public CLI/SDK/runner surface must not expose incremental marker `{marker}`"
        );
    }
}

#[test]
fn syntax_cache_ignores_unrelated_rule_edits() {
    let temp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    write_syntax_cache_rule_repo(temp.path(), "v1");

    let cold = run_syntax_cache_check(temp.path(), cache.path());
    let warm = run_syntax_cache_check(temp.path(), cache.path());
    let warm_signatures = syntax_layer_manifest_signatures(cache.path());

    assert!(
        warm_signatures
            .iter()
            .any(|signature| signature.contains("polint.go.syntax")),
        "expected Go syntax layer manifest: {warm_signatures:#?}"
    );
    assert!(
        warm_signatures
            .iter()
            .any(|signature| signature.contains("polint.ts.syntax")),
        "expected TS syntax layer manifest: {warm_signatures:#?}"
    );

    write_syntax_cache_rule_repo(temp.path(), "v2");
    let after_rule_edit = run_syntax_cache_check(temp.path(), cache.path());
    let after_rule_edit_signatures = syntax_layer_manifest_signatures(cache.path());

    assert_eq!(warm, cold);
    assert_eq!(after_rule_edit, cold);
    assert_eq!(after_rule_edit_signatures, warm_signatures);

    for public_json in [&cold, &warm, &after_rule_edit] {
        assert_layer_cache_vocabulary_is_internal(public_json);
        let report: polint::sdk::prelude::PolintReport = serde_json::from_str(public_json)
            .unwrap_or_else(|error| {
                panic!("stdout was not public check JSON: {error}\n{public_json}")
            });
        assert!(
            report.diagnostics.is_empty(),
            "syntax cache fixture should not emit diagnostics: {report:#?}"
        );
    }

    let rule_source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(rule_source.contains("use polint::sdk::prelude::*;"));
    assert!(rule_source.contains("polint::runner::run_cli"));
}

fn write_syntax_cache_rule_repo(root: &Path, marker: &str) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    let rule_source = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/syntax-cache-probe",
    description = "Syntax cache probe __MARKER__.",
    severity = "warn"
)]
fn syntax_cache_probe(_ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    let _marker = "__MARKER__";
    let _import_count = imports.iter().count();
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![syntax_cache_probe()])
}
"#
    .replace("__MARKER__", marker);
    write_file(&root.join(".polint/rules/src/main.rs"), &rule_source);
    write_file(
        &root.join("src/main.go"),
        r#"package main

import "fmt"

func main() {
	fmt.Println("ok")
}
"#,
    );
    write_file(
        &root.join("src/app.ts"),
        r#"export function app() {
  return "ok";
}
"#,
    );
}

fn run_syntax_cache_check(root: &Path, cache_root: &Path) -> String {
    let mut command = polint_cmd();
    command.env("POLINT_CACHE_DIR", cache_root);
    stdout_string(
        command
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    )
}

fn syntax_layer_manifest_signatures(cache_root: &Path) -> BTreeSet<String> {
    let manifests_dir = cache_root.join("layers/manifests");
    let mut paths = Vec::new();
    collect_cache_json_paths(&manifests_dir, &mut paths);
    paths
        .into_iter()
        .filter_map(|path| syntax_layer_manifest_signature(&path))
        .collect()
}

fn syntax_layer_manifest_signature(path: &Path) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let lossy = String::from_utf8_lossy(&raw);
    let provider_id = if lossy.contains("polint.go.syntax") {
        "polint.go.syntax"
    } else if lossy.contains("polint.ts.syntax") {
        "polint.ts.syntax"
    } else {
        return None;
    };
    let file_name = path.file_name()?.to_string_lossy();
    let hex = raw
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Some(format!("{provider_id}|{file_name}|{hex}"))
}

fn assert_layer_cache_vocabulary_is_internal(public_json: &str) {
    for marker in [
        "LayerCacheManifest",
        "LayerCacheStore",
        "LayerKey",
        "provider_output.polint",
        "verified_reuse",
    ] {
        assert!(
            !public_json.contains(marker),
            "public check JSON must not leak layer cache marker `{marker}`:\n{public_json}"
        );
    }
}

const INTERNAL_LAYER_CACHE_PUBLIC_MARKERS: &[&str] = &[
    "LayerCacheManifest",
    "LayerCacheStore",
    "DependencyIndex",
    "ChangeSet",
    "InvalidationPlan",
    "LayerKey",
    "KernelRunReport",
    "provider_output.polint",
    "verified_reuse",
    "invalid_evicted_reads",
    "layer_cache",
];

#[test]
fn layer_cache_internals_stay_private() {
    let temp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    write_layer_cache_public_rule_repo(temp.path());

    let run_check = || {
        let mut command = polint_cmd();
        command.env("POLINT_CACHE_DIR", cache.path());
        stdout_string(
            command
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
    };
    let first = run_check();
    let second = run_check();

    assert_eq!(
        first, second,
        "public check JSON should stay byte-identical across warm layer-cache runs"
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&first)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{first}"));
    assert!(
        report.diagnostics.is_empty(),
        "layer-cache public fixture should not emit diagnostics: {report:#?}"
    );

    assert_layer_cache_public_json_is_private(&first);
    assert_layer_cache_public_json_is_private(&second);
    assert_layer_cache_public_surfaces_are_private();
    assert_layer_cache_cli_help_is_private();

    let rule_source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(rule_source.contains("use polint::sdk::prelude::*;"));
    assert!(rule_source.contains("polint::runner::run_cli"));
    for forbidden in [
        concat!("polint::", "core"),
        concat!("polint::", "analysis_kernel"),
        concat!("polint::", "go"),
        concat!("polint::", "ts"),
        "LayerCache",
        "KernelRunReport",
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !rule_source.contains(forbidden),
            "external rule source must not depend on internal API `{forbidden}`:\n{rule_source}"
        );
    }
}

#[test]
fn semantic_index_internals_stay_private() {
    let temp = tempfile::tempdir().unwrap();
    write_semantic_index_public_rule_repo(temp.path());

    let public_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&public_json)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{public_json}"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "local/semantic-public-probe"),
        "external semantic public rule should run: {report:#?}"
    );

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{inspect_json}"));
    assert_eq!(
        inspect["rules"][0]["rule_id"],
        "local/semantic-public-probe"
    );

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["failed"], 0);

    for output in [&public_json, &inspect_json, &test_json] {
        assert_semantic_index_public_output_is_private(output);
    }

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("Symbols<'_>"));
    assert!(source.contains("References<'_>"));
    assert!(source.contains("polint::runner::run_cli"));
    assert_public_symbol_rule_source(&source);

    let docs =
        fs::read_to_string(repo_root().join("docs/facts/symbols-and-references.md")).unwrap();
    assert!(
        docs.contains("scopes/import closure/resolution-step rows remain internal"),
        "public docs should state semantic internals remain internal"
    );
    assert!(
        docs.contains("generated or external semantic evidence"),
        "public docs should describe bounded generated/external evidence"
    );
}

fn assert_semantic_index_public_output_is_private(output: &str) {
    for marker in [
        "SemanticIndex",
        "ScopeFact",
        "SemanticImportFact",
        "ResolutionFact",
        "GeneratedSymbolFact",
        "StableExportIdentity",
        "alias_reexport_closure",
        "metadata.precision",
        "ProviderOutputMeta",
        "KernelRunReport",
        "polint-go-symbols-semantic-1",
        "tests/eval-fixtures",
    ] {
        assert!(
            !output.contains(marker),
            "public output must not leak semantic internal marker `{marker}`:\n{output}"
        );
    }
}

#[test]
fn semantic_mir_internals_stay_private() {
    let temp = tempfile::tempdir().unwrap();
    write_semantic_mir_public_rule_repo(temp.path());

    let check_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&check_json)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{check_json}"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "local/semantic-mir-public-probe"),
        "external semantic MIR public-boundary rule should run: {report:#?}"
    );
    assert_semantic_mir_public_output_is_private(&check_json);

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{inspect_json}"));
    assert_eq!(
        inspect["rules"][0]["rule_id"],
        "local/semantic-mir-public-probe"
    );
    let fact_views = inspect["rules"][0]["fact_views"]
        .as_array()
        .unwrap_or_else(|| panic!("fact_views should be an array: {inspect:#?}"));
    for canonical_path in [
        "polint::sdk::facts::ModuleGraphFacts<'_>",
        "polint::sdk::facts::References<'_>",
        "polint::sdk::facts::ResolvedImports<'_>",
        "polint::sdk::facts::Symbols<'_>",
    ] {
        assert!(
            fact_views
                .iter()
                .any(|view| view["canonical_path"] == canonical_path),
            "inspect JSON should include public fact view {canonical_path}: {inspect_json}"
        );
    }

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["failed"], 0);

    for output in [&check_json, &inspect_json, &test_json] {
        assert_semantic_mir_public_output_is_private(output);
    }
    assert_semantic_mir_public_surfaces_are_private();
    assert_semantic_mir_cli_help_is_private();

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("ResolvedImports<'_>"));
    assert!(source.contains("ModuleGraphFacts<'_>"));
    assert!(source.contains("Symbols<'_>"));
    assert!(source.contains("References<'_>"));
    assert!(source.contains("polint::runner::run_cli"));
    assert_semantic_mir_public_rule_source(&source);
}

fn assert_semantic_mir_public_output_is_private(output: &str) {
    for marker in SEMANTIC_MIR_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !output.contains(marker),
            "public output must not leak semantic MIR internal marker `{marker}`:\n{output}"
        );
    }
}

fn assert_semantic_mir_public_surfaces_are_private() {
    let root = repo_root();
    let lib_rs = fs::read_to_string(root.join("crates/polint/src/lib.rs")).unwrap();
    let public_lib_rs = lib_rs
        .split("pub(crate) mod analysis;")
        .next()
        .unwrap_or(&lib_rs);
    let mut public_surface = public_lib_rs.to_string();
    for path in [
        root.join("README.md"),
        root.join("docs"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&public_surface_text(&path));
    }

    for marker in SEMANTIC_MIR_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !public_surface.contains(marker),
            "public docs/CLI/SDK/runner/crate-root source must not expose semantic MIR marker `{marker}`"
        );
    }
}

fn public_rule_help_outputs() -> [String; 5] {
    [
        polint_help(&["--help"]),
        polint_help(&["check", "--help"]),
        polint_help(&["inspect", "--help"]),
        polint_help(&["inspect", "rule", "--help"]),
        polint_help(&["test", "--help"]),
    ]
}

fn assert_semantic_mir_cli_help_is_private() {
    let help_outputs = public_rule_help_outputs();

    for help in help_outputs {
        for marker in SEMANTIC_MIR_INTERNAL_PUBLIC_MARKERS {
            assert!(
                !help.contains(marker),
                "public CLI help must not expose semantic MIR marker `{marker}`:\n{help}"
            );
        }
    }
}

const SEMANTIC_MIR_INTERNAL_PUBLIC_MARKERS: &[&str] = &[
    "polint.semantic_mir",
    "semantic-mir-facts",
    "MirBody",
    "MirOperation",
    "PlaceFact",
    "UnsupportedSemanticFact",
    "SemanticStore",
    "analysis::mir",
    "analysis::places",
    "mir.bodies",
    "mir.operations",
    "mir.places",
    "mir.unsupported",
    "Mir<'_>",
    "Places<'_>",
    "polint mir",
];

fn assert_semantic_mir_public_rule_source(source: &str) {
    assert!(
        source.contains("use polint::sdk::prelude::*;"),
        "external rule must import the public SDK prelude only:\n{source}"
    );
    assert!(
        source.contains("ResolvedImports<'_>")
            && source.contains("ModuleGraphFacts<'_>")
            && source.contains("Symbols<'_>")
            && source.contains("References<'_>"),
        "external rule must request supported public fact views through its signature:\n{source}"
    );
    for forbidden in [
        concat!("polint::", "analysis"),
        concat!("polint::", "analysis_kernel"),
        concat!("polint::", "core"),
        concat!("polint::", "go"),
        concat!("polint::", "ts"),
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !source.contains(forbidden),
            "external rule source must not depend on internal API `{forbidden}`:\n{source}"
        );
    }
    assert_semantic_mir_public_output_is_private(source);
}

#[test]
fn cfg_public_no_leak() {
    assert_cfg_public_surfaces_are_private();
    assert_cfg_cli_help_is_private();
}

#[test]
fn type_value_alias_public_no_leak() {
    let temp = tempfile::tempdir().unwrap();
    write_type_value_alias_public_rule_repo(temp.path());

    let check_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let _report: polint::sdk::prelude::PolintReport = serde_json::from_str(&check_json)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{check_json}"));

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{inspect_json}"));
    assert_eq!(
        inspect["rules"][0]["rule_id"],
        "local/type-value-alias-public-probe"
    );

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["failed"], 0);

    for output in [&check_json, &inspect_json, &test_json] {
        assert_type_value_alias_public_output_is_private(output);
    }
    assert_type_value_alias_public_surfaces_are_private();
    assert_type_value_alias_cli_help_is_private();
}

#[test]
fn direct_calls_internals_stay_private() {
    let temp = tempfile::tempdir().unwrap();
    write_direct_calls_public_rule_repo(temp.path());

    let check_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&check_json)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{check_json}"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "local/direct-calls-public-probe"),
        "external direct-calls public-boundary rule should run: {report:#?}"
    );

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{inspect_json}"));
    assert_eq!(
        inspect["rules"][0]["rule_id"],
        "local/direct-calls-public-probe"
    );
    let fact_views = inspect["rules"][0]["fact_views"]
        .as_array()
        .unwrap_or_else(|| panic!("fact_views should be an array: {inspect:#?}"));
    for canonical_path in [
        "polint::sdk::facts::ModuleGraphFacts<'_>",
        "polint::sdk::facts::References<'_>",
        "polint::sdk::facts::ResolvedImports<'_>",
        "polint::sdk::facts::Symbols<'_>",
    ] {
        assert!(
            fact_views
                .iter()
                .any(|view| view["canonical_path"] == canonical_path),
            "inspect JSON should include public fact view {canonical_path}: {inspect_json}"
        );
    }

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["failed"], 0);

    for output in [&check_json, &inspect_json, &test_json] {
        assert_direct_calls_public_output_is_private(output);
    }
    assert_direct_calls_public_surfaces_are_private();
    assert_direct_calls_cli_help_is_private();

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("ResolvedImports<'_>"));
    assert!(source.contains("ModuleGraphFacts<'_>"));
    assert!(source.contains("Symbols<'_>"));
    assert!(source.contains("References<'_>"));
    assert!(source.contains("polint::runner::run_cli"));
    assert_direct_calls_public_rule_source(&source);
}

#[test]
fn abstract_domain_internals_stay_private() {
    let temp = tempfile::tempdir().unwrap();
    write_abstract_domains_public_rule_repo(temp.path());

    let check_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&check_json)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{check_json}"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "local/abstract-domains-public-probe"),
        "external abstract-domain public-boundary rule should run: {report:#?}"
    );

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{inspect_json}"));
    assert_eq!(
        inspect["rules"][0]["rule_id"],
        "local/abstract-domains-public-probe"
    );
    let fact_views = inspect["rules"][0]["fact_views"]
        .as_array()
        .unwrap_or_else(|| panic!("fact_views should be an array: {inspect:#?}"));
    for canonical_path in [
        "polint::sdk::facts::ComplexityMetrics<'_>",
        "polint::sdk::facts::FileMetrics<'_>",
        "polint::sdk::facts::FunctionMetrics<'_>",
        "polint::sdk::facts::ModuleGraphFacts<'_>",
        "polint::sdk::facts::References<'_>",
        "polint::sdk::facts::ResolvedImports<'_>",
        "polint::sdk::facts::Symbols<'_>",
    ] {
        assert!(
            fact_views
                .iter()
                .any(|view| view["canonical_path"] == canonical_path),
            "inspect JSON should include public fact view {canonical_path}: {inspect_json}"
        );
    }

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["failed"], 0);

    for output in [&check_json, &inspect_json, &test_json] {
        assert_abstract_domains_public_output_is_private(output);
    }
    assert_abstract_domains_public_surfaces_are_private();
    assert_abstract_domains_cli_help_is_private();

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("ResolvedImports<'_>"));
    assert!(source.contains("ModuleGraphFacts<'_>"));
    assert!(source.contains("Symbols<'_>"));
    assert!(source.contains("References<'_>"));
    assert!(source.contains("FileMetrics<'_>"));
    assert!(source.contains("FunctionMetrics<'_>"));
    assert!(source.contains("ComplexityMetrics<'_>"));
    assert!(source.contains("polint::runner::run_cli"));
    assert_abstract_domains_public_rule_source(&source);
}

/// Whether `text` mentions `marker`. A view marker such as `Types<'_>` names
/// that view, so a longer view name ending the same way (`GoTypes<'_>`, the
/// typed Go frontend's view) does not count as a mention.
fn mentions_marker(text: &str, marker: &str) -> bool {
    if !marker.ends_with("<'_>") {
        return text.contains(marker);
    }
    text.match_indices(marker).any(|(at, _)| {
        !text[..at]
            .chars()
            .next_back()
            .is_some_and(|before| before.is_alphanumeric() || before == '_')
    })
}

fn assert_type_value_alias_public_output_is_private(output: &str) {
    for marker in TYPE_VALUE_ALIAS_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !mentions_marker(output, marker),
            "public output must not leak type/value/alias internal marker `{marker}`:\n{output}"
        );
    }
}

fn assert_direct_calls_public_output_is_private(output: &str) {
    for marker in DIRECT_CALLS_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !output.contains(marker),
            "public output must not leak direct-call internal marker `{marker}`:\n{output}"
        );
    }
}

fn assert_abstract_domains_public_output_is_private(output: &str) {
    for marker in ABSTRACT_DOMAINS_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !output.contains(marker),
            "public output must not leak abstract-domain internal marker `{marker}`:\n{output}"
        );
    }
}

fn assert_type_value_alias_public_surfaces_are_private() {
    let root = repo_root();
    let lib_rs = fs::read_to_string(root.join("crates/polint/src/lib.rs")).unwrap();
    let public_lib_rs = lib_rs
        .split("pub(crate) mod analysis;")
        .next()
        .unwrap_or(&lib_rs);
    let mut public_surface = public_lib_rs.to_string();
    for path in [
        root.join("README.md"),
        root.join("docs/API-VISIBILITY-PLAN.md"),
        root.join("docs/facts"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&public_surface_text(&path));
    }

    for marker in TYPE_VALUE_ALIAS_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !mentions_marker(&public_surface, marker),
            "public README/docs/facts/CLI/SDK/runner/crate-root source must not expose type/value/alias marker `{marker}`"
        );
    }
}

fn assert_abstract_domains_public_surfaces_are_private() {
    let root = repo_root();
    let lib_rs = fs::read_to_string(root.join("crates/polint/src/lib.rs")).unwrap();
    let public_lib_rs = lib_rs
        .split("pub(crate) mod analysis;")
        .next()
        .unwrap_or(&lib_rs);
    let mut public_surface = public_lib_rs.to_string();
    for path in [
        root.join("README.md"),
        root.join("docs/facts"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&public_surface_text(&path));
    }

    for marker in ABSTRACT_DOMAINS_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !public_surface.contains(marker),
            "public README/docs/facts/CLI/SDK/runner/crate-root source must not expose abstract-domain marker `{marker}`"
        );
    }
}

fn assert_type_value_alias_cli_help_is_private() {
    let help_outputs = public_rule_help_outputs();

    for help in help_outputs {
        for marker in TYPE_VALUE_ALIAS_INTERNAL_PUBLIC_MARKERS {
            assert!(
                !mentions_marker(&help, marker),
                "public CLI help must not expose type/value/alias marker `{marker}`:\n{help}"
            );
        }
    }
}

fn assert_abstract_domains_cli_help_is_private() {
    let help_outputs = public_rule_help_outputs();

    for help in help_outputs {
        for marker in ABSTRACT_DOMAINS_INTERNAL_PUBLIC_MARKERS {
            assert!(
                !help.contains(marker),
                "public CLI help must not expose abstract-domain marker `{marker}`:\n{help}"
            );
        }
    }
}

const TYPE_VALUE_ALIAS_INTERNAL_PUBLIC_MARKERS: &[&str] = &[
    "polint.type_value_alias",
    "type-value-alias-facts",
    "TypeFact",
    "NarrowedTypeFact",
    "ValueFact",
    "AllocationTokenFact",
    "AccessPathFact",
    "PointsToConstraintFact",
    "AliasAnswerFact",
    "PointsToSetFact",
    "Types<'_>",
    "Values<'_>",
    "Aliases<'_>",
    "points-to",
    "type_value_alias",
];

fn write_type_value_alias_public_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        TYPE_VALUE_ALIAS_PUBLIC_RULE_SOURCE,
    );
    write_type_value_alias_public_fixture_files(root);

    let case_root = root.join(".polint/tests/rules/type_value_alias_public/basic");
    write_file(
        &case_root.join("polint-test.toml"),
        r#"
rule = "local/type-value-alias-public-probe"
paths = ["src/**"]

[[expect.diagnostic]]
rule_id = "local/type-value-alias-public-probe"
file = "<workspace>"
severity = "warn"
message_contains = "public facts remain compatible while private analysis stays private"
"#,
    );
    write_type_value_alias_public_fixture_files(&case_root);
}

const TYPE_VALUE_ALIAS_PUBLIC_RULE_SOURCE: &str = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/type-value-alias-public-probe",
    description = "Reads supported public facts while private analysis facts stay private.",
    severity = "warn"
)]
fn type_value_alias_public_probe(
    ctx: &mut RuleCtx<'_>,
    imports: Imports<'_>,
    file_metrics: FileMetrics<'_>,
) -> RuleResult {
    let import_count = imports.iter().count();
    let file_metric_count = file_metrics.iter().count();
    let public_count = import_count + file_metric_count;
    if public_count == 0 {
        return Ok(());
    }

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "public facts remain compatible while private analysis stays private",
        )
        .with_evidence("imports", import_count.to_string())
        .with_evidence("file_metrics", file_metric_count.to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![type_value_alias_public_probe()])
}
"#;

fn write_type_value_alias_public_fixture_files(root: &Path) {
    write_file(
        &root.join("src/app.ts"),
        r#"import { value } from "./value";

export function app(): number {
  const box = { value };
  return box.value;
}
"#,
    );
    write_file(&root.join("src/value.ts"), "export const value = 1;\n");
}

const ABSTRACT_DOMAINS_INTERNAL_PUBLIC_MARKERS: &[&str] = &[
    "polint.abstract_domains",
    "abstract-domain-facts",
    "DomainObservation",
    "DomainEvent",
    "Nilness<'_>",
    "Truthiness<'_>",
    "Constants<'_>",
    "StringValues<'_>",
    "Initializedness<'_>",
    "AbstractDomains<'_>",
];

fn assert_direct_calls_public_surfaces_are_private() {
    let root = repo_root();
    let lib_rs = fs::read_to_string(root.join("crates/polint/src/lib.rs")).unwrap();
    let public_lib_rs = lib_rs
        .split("pub(crate) mod analysis;")
        .next()
        .unwrap_or(&lib_rs);
    let mut public_surface = public_lib_rs.to_string();
    for path in [
        root.join("README.md"),
        root.join("docs/facts"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&public_surface_text(&path));
    }

    for marker in DIRECT_CALLS_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !public_surface.contains(marker),
            "public README/docs/facts/CLI/SDK/runner/crate-root source must not expose direct-call marker `{marker}`"
        );
    }
}

fn assert_direct_calls_cli_help_is_private() {
    let help_outputs = public_rule_help_outputs();

    for help in help_outputs {
        for marker in DIRECT_CALLS_INTERNAL_PUBLIC_MARKERS {
            assert!(
                !help.contains(marker),
                "public CLI help must not expose direct-call marker `{marker}`:\n{help}"
            );
        }
    }
}

const DIRECT_CALLS_INTERNAL_PUBLIC_MARKERS: &[&str] = &[
    "polint.calls",
    "calls-facts-1",
    "CallSiteFact",
    "CallTargetFact",
    "UnresolvedCallFact",
    "analysis::calls",
    "direct-call-facts",
    "CallEdges<'_>",
];

fn assert_cfg_public_surfaces_are_private() {
    let root = repo_root();
    let lib_rs = fs::read_to_string(root.join("crates/polint/src/lib.rs")).unwrap();
    let public_lib_rs = lib_rs
        .split("pub(crate) mod analysis;")
        .next()
        .unwrap_or(&lib_rs);
    let mut public_surface = public_lib_rs.to_string();
    for path in [
        root.join("README.md"),
        root.join("docs/facts"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&public_surface_text(&path));
    }

    for marker in CFG_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !public_surface.contains(marker),
            "public README/docs/facts/CLI/SDK/runner/crate-root source must not expose CFG marker `{marker}`"
        );
    }
}

fn assert_cfg_cli_help_is_private() {
    let help_outputs = public_rule_help_outputs();

    for help in help_outputs {
        for marker in CFG_INTERNAL_PUBLIC_MARKERS {
            assert!(
                !help.contains(marker),
                "public CLI help must not expose CFG marker `{marker}`:\n{help}"
            );
        }
    }
}

const CFG_INTERNAL_PUBLIC_MARKERS: &[&str] = &[
    "polint.cfg",
    "cfg-facts-1",
    "CfgFunction",
    "CfgNode",
    "BasicBlock",
    "CfgEdge",
    "CfgReachability",
    "CfgDominator",
    "CfgPostDominator",
    "CfgControlDependence",
    "UnsupportedControlFlow",
    "analysis::cfg",
];

fn write_abstract_domains_public_rule_repo(root: &Path) {
    assert_abstract_domains_public_rule_source(ABSTRACT_DOMAINS_PUBLIC_RULE_SOURCE);
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["web/src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        ABSTRACT_DOMAINS_PUBLIC_RULE_SOURCE,
    );
    write_abstract_domains_public_fixture_files(root);

    let case_root = root.join(".polint/tests/rules/abstract_domains_public/basic");
    write_file(
        &case_root.join("polint-test.toml"),
        r#"
rule = "local/abstract-domains-public-probe"
paths = ["web/src/**"]

[[expect.diagnostic]]
rule_id = "local/abstract-domains-public-probe"
file = "<workspace>"
severity = "warn"
message_contains = "public facts remain compatible while abstract domains stay private"
"#,
    );
    write_abstract_domains_public_fixture_files(&case_root);
}

const ABSTRACT_DOMAINS_PUBLIC_RULE_SOURCE: &str = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/abstract-domains-public-probe",
    description = "Reads supported public facts while abstract domain facts stay private.",
    severity = "warn"
)]
fn abstract_domains_public_probe(
    ctx: &mut RuleCtx<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
    file_metrics: FileMetrics<'_>,
    function_metrics: FunctionMetrics<'_>,
    complexity_metrics: ComplexityMetrics<'_>,
) -> RuleResult {
    let resolved_count = resolved.iter().count();
    let edge_count = graph.edges().len();
    let symbol_count = symbols.iter().count();
    let reference_count = references.iter().count();
    let file_metric_count = file_metrics.iter().count();
    let function_metric_count = function_metrics.iter().count();
    let complexity_metric_count = complexity_metrics.iter().count();
    let public_fact_count = resolved_count
        + edge_count
        + symbol_count
        + reference_count
        + file_metric_count
        + function_metric_count
        + complexity_metric_count;
    if public_fact_count == 0 {
        return Ok(());
    }

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "public facts remain compatible while abstract domains stay private",
        )
        .with_evidence("resolved_imports", resolved_count.to_string())
        .with_evidence("module_edges", edge_count.to_string())
        .with_evidence("symbols", symbol_count.to_string())
        .with_evidence("references", reference_count.to_string())
        .with_evidence("file_metrics", file_metric_count.to_string())
        .with_evidence("function_metrics", function_metric_count.to_string())
        .with_evidence("complexity_metrics", complexity_metric_count.to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![abstract_domains_public_probe()])
}
"#;

fn assert_abstract_domains_public_rule_source(source: &str) {
    assert!(
        source.contains("use polint::sdk::prelude::*;"),
        "external rule must import the public SDK prelude only:\n{source}"
    );
    assert!(
        source.contains("ResolvedImports<'_>")
            && source.contains("ModuleGraphFacts<'_>")
            && source.contains("Symbols<'_>")
            && source.contains("References<'_>")
            && source.contains("FileMetrics<'_>")
            && source.contains("FunctionMetrics<'_>")
            && source.contains("ComplexityMetrics<'_>"),
        "external rule must request supported public fact views through its signature:\n{source}"
    );
    for forbidden in [
        concat!("polint::", "analysis"),
        concat!("polint::", "analysis_kernel"),
        concat!("polint::", "core"),
        concat!("polint::", "graph"),
        concat!("polint::", "go"),
        concat!("polint::", "ts"),
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !source.contains(forbidden),
            "external rule source must not depend on internal API `{forbidden}`:\n{source}"
        );
    }
    assert_abstract_domains_public_output_is_private(source);
}

fn write_abstract_domains_public_fixture_files(root: &Path) {
    write_file(
        &root.join("web/package.json"),
        r#"{"name":"abstract-domains-public-fixture","private":true,"type":"module"}"#,
    );
    write_file(
        &root.join("web/src/lib.ts"),
        r#"export function helper(input: string) {
  return input.trim();
}
"#,
    );
    write_file(
        &root.join("web/src/app.ts"),
        r#"import { helper } from "./lib";

export function render(name: string) {
  return helper(name);
}
"#,
    );
}

fn write_direct_calls_public_rule_repo(root: &Path) {
    assert_direct_calls_public_rule_source(DIRECT_CALLS_PUBLIC_RULE_SOURCE);
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**", "web/src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        DIRECT_CALLS_PUBLIC_RULE_SOURCE,
    );
    write_direct_calls_public_fixture_files(root);

    let case_root = root.join(".polint/tests/rules/direct_calls_public/basic");
    write_file(
        &case_root.join("polint-test.toml"),
        r#"
rule = "local/direct-calls-public-probe"
paths = ["src/**", "web/src/**"]

[[expect.diagnostic]]
rule_id = "local/direct-calls-public-probe"
file = "<workspace>"
severity = "warn"
message_contains = "public facts remain compatible while direct calls stay private"
"#,
    );
    write_direct_calls_public_fixture_files(&case_root);
}

const DIRECT_CALLS_PUBLIC_RULE_SOURCE: &str = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/direct-calls-public-probe",
    description = "Reads supported public facts while direct call facts stay private.",
    severity = "warn"
)]
fn direct_calls_public_probe(
    ctx: &mut RuleCtx<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    let resolved_count = resolved.iter().count();
    let edge_count = graph.edges().len();
    let symbol_count = symbols.iter().count();
    let reference_count = references.iter().count();
    if resolved_count == 0 && edge_count == 0 && symbol_count == 0 && reference_count == 0 {
        return Ok(());
    }

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "public facts remain compatible while direct calls stay private",
        )
        .with_evidence("resolved_imports", resolved_count.to_string())
        .with_evidence("module_edges", edge_count.to_string())
        .with_evidence("symbols", symbol_count.to_string())
        .with_evidence("references", reference_count.to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![direct_calls_public_probe()])
}
"#;

fn assert_direct_calls_public_rule_source(source: &str) {
    assert!(
        source.contains("use polint::sdk::prelude::*;"),
        "external rule must import the public SDK prelude only:\n{source}"
    );
    assert!(
        source.contains("ResolvedImports<'_>")
            && source.contains("ModuleGraphFacts<'_>")
            && source.contains("Symbols<'_>")
            && source.contains("References<'_>"),
        "external rule must request supported public fact views through its signature:\n{source}"
    );
    for forbidden in [
        concat!("polint::", "analysis"),
        concat!("polint::", "analysis_kernel"),
        concat!("polint::", "core"),
        concat!("polint::", "graph"),
        concat!("polint::", "go"),
        concat!("polint::", "ts"),
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !source.contains(forbidden),
            "external rule source must not depend on internal API `{forbidden}`:\n{source}"
        );
    }
    assert_direct_calls_public_output_is_private(source);
}

fn write_direct_calls_public_fixture_files(root: &Path) {
    write_file(
        &root.join("go.mod"),
        r#"module example.com/directcallspublic

go 1.22
"#,
    );
    write_file(
        &root.join("src/service/service.go"),
        r#"package service

import "fmt"

func FormatUser(name string) string {
	if name == "" {
		return fmt.Sprint("anonymous")
	}
	return name
}
"#,
    );
    write_file(
        &root.join("web/package.json"),
        r#"{"name":"direct-calls-public-fixture","private":true,"type":"module"}"#,
    );
    write_file(
        &root.join("web/src/lib.ts"),
        r#"export function helper(input: string) {
  return input.trim();
}
"#,
    );
    write_file(
        &root.join("web/src/app.ts"),
        r#"import { helper } from "./lib";

export function render(name: string) {
  return helper(name);
}
"#,
    );
}

fn write_semantic_mir_public_rule_repo(root: &Path) {
    assert_semantic_mir_public_rule_source(SEMANTIC_MIR_PUBLIC_RULE_SOURCE);
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**", "web/src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        SEMANTIC_MIR_PUBLIC_RULE_SOURCE,
    );
    write_semantic_mir_fixture_files(root);

    let case_root = root.join(".polint/tests/rules/semantic_mir_public/basic");
    write_file(
        &case_root.join("polint-test.toml"),
        r#"
rule = "local/semantic-mir-public-probe"
paths = ["src/**", "web/src/**"]

[[expect.diagnostic]]
rule_id = "local/semantic-mir-public-probe"
file = "<workspace>"
severity = "warn"
message_contains = "public facts remain compatible"
"#,
    );
    write_semantic_mir_fixture_files(&case_root);
}

const SEMANTIC_MIR_PUBLIC_RULE_SOURCE: &str = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/semantic-mir-public-probe",
    description = "Reads supported public facts while semantic MIR stays private.",
    severity = "warn"
)]
fn semantic_mir_public_probe(
    ctx: &mut RuleCtx<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    let resolved_count = resolved.iter().count();
    let edge_count = graph.edges().len();
    let symbol_count = symbols.iter().count();
    let reference_count = references.iter().count();
    if resolved_count == 0 && edge_count == 0 && symbol_count == 0 && reference_count == 0 {
        return Ok(());
    }

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "public facts remain compatible",
        )
        .with_evidence("resolved_imports", resolved_count.to_string())
        .with_evidence("module_edges", edge_count.to_string())
        .with_evidence("symbols", symbol_count.to_string())
        .with_evidence("references", reference_count.to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![semantic_mir_public_probe()])
}
"#;

fn write_semantic_mir_fixture_files(root: &Path) {
    write_file(
        &root.join("go.mod"),
        r#"module example.com/semanticmirpublic

go 1.22
"#,
    );
    write_file(
        &root.join("src/service/service.go"),
        r#"package service

import "fmt"

func FormatUser(name string) string {
    if name == "" {
        return fmt.Sprint("anonymous")
    }
    return name
}
"#,
    );
    write_file(
        &root.join("web/package.json"),
        r#"{"name":"semantic-mir-public-fixture","private":true,"type":"module"}"#,
    );
    write_file(
        &root.join("web/src/lib.ts"),
        r#"export function helper(input: string) {
  return input.trim();
}
"#,
    );
    write_file(
        &root.join("web/src/app.ts"),
        r#"import { helper } from "./lib";

export function render(name: string) {
  return helper(name);
}
"#,
    );
    write_file(
        &root.join("web/src/widget.js"),
        r#"export function widget(items) {
  return items;
}
"#,
    );
}

#[test]
fn module_topology_internals_stay_private() {
    let temp = tempfile::tempdir().unwrap();
    write_module_topology_public_rule_repo(temp.path());

    let check_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&check_json)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{check_json}"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "local/module-relationships-public"),
        "external module relationship rule should run through public SDK views: {report:#?}"
    );

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{inspect_json}"));
    assert_eq!(
        inspect["rules"][0]["rule_id"],
        "local/module-relationships-public"
    );
    let fact_views = inspect["rules"][0]["fact_views"]
        .as_array()
        .unwrap_or_else(|| panic!("fact_views should be an array: {inspect:#?}"));
    assert!(fact_views.iter().any(|view| {
        view["canonical_path"] == "polint::sdk::facts::ResolvedImports<'_>"
            && view["capability"] == "resolved_imports"
    }));
    assert!(fact_views.iter().any(|view| {
        view["canonical_path"] == "polint::sdk::facts::ModuleGraphFacts<'_>"
            && view["capability"] == "module_graph"
    }));

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["failed"], 0);

    for output in [&check_json, &inspect_json, &test_json] {
        assert_module_topology_public_output_is_private(output);
    }
    assert_module_topology_public_surfaces_are_private();
    assert_module_topology_cli_help_is_private();

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("ResolvedImports<'_>"));
    assert!(source.contains("ModuleGraphFacts<'_>"));
    assert!(source.contains("polint::runner::run_cli"));
    assert_public_relationship_rule_source(&source);

    let docs = fs::read_to_string(repo_root().join("docs/facts/imports.md")).unwrap();
    assert!(
        docs.contains(
            "ResolvedImports<'_>` and `ModuleGraphFacts<'_>` remain the supported public relationship surfaces"
        ),
        "public import docs should clarify that richer topology internals are not SDK views"
    );
}

fn assert_module_topology_public_output_is_private(output: &str) {
    for marker in MODULE_TOPOLOGY_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !output.contains(marker),
            "public output must not leak module-topology internal marker `{marker}`:\n{output}"
        );
    }
}

fn assert_module_topology_public_surfaces_are_private() {
    let root = repo_root();
    let mut public_surface = String::new();
    for path in [
        root.join("crates/polint/src/lib.rs"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&source_tree_text(&path));
    }

    for marker in MODULE_TOPOLOGY_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !public_surface.contains(marker),
            "public crate-root/CLI/SDK/runner source must not expose module-topology marker `{marker}`"
        );
    }
}

fn assert_module_topology_cli_help_is_private() {
    let help_outputs = public_rule_help_outputs();

    for help in help_outputs {
        for marker in [
            "topology",
            "Packages",
            "Dependencies",
            "SourceSets",
            "RepoTopology",
        ] {
            assert!(
                !help.contains(marker),
                "public CLI help must not expose module-topology marker `{marker}`:\n{help}"
            );
        }
    }
}

const MODULE_TOPOLOGY_INTERNAL_PUBLIC_MARKERS: &[&str] = &[
    "workspace_roots",
    "topology_packages",
    "source_sets",
    "dependency_requirements",
    "resolved_dependency_edges",
    "import_to_package_edges",
    "repo_topology_overlays",
    "polint.module_topology",
    "module-topology-facts",
    "Packages<'_>",
    "Dependencies<'_>",
    "SourceSets<'_>",
    "RepoTopology<'_>",
];

fn assert_public_relationship_rule_source(source: &str) {
    assert!(
        source.contains("use polint::sdk::prelude::*;"),
        "external rule must import the public SDK prelude only:\n{source}"
    );
    assert!(
        source.contains("ResolvedImports<'_>") && source.contains("ModuleGraphFacts<'_>"),
        "external rule must request public relationship facts through its signature:\n{source}"
    );
    for forbidden in [
        concat!("polint::", "core"),
        concat!("polint::", "module_graph"),
        concat!("polint::", "analysis_kernel"),
        concat!("polint::", "go"),
        concat!("polint::", "ts"),
        "Capabilities::new(",
        "impl Rule for",
        "workspace_roots",
        "topology_packages",
        "source_sets",
        "dependency_requirements",
        "resolved_dependency_edges",
        "import_to_package_edges",
        "repo_topology_overlays",
        "polint.module_topology",
        "module-topology-facts",
    ] {
        assert!(
            !source.contains(forbidden),
            "external rule source must not depend on internal API `{forbidden}`:\n{source}"
        );
    }
}

fn write_module_topology_public_rule_repo(root: &Path) {
    assert_public_relationship_rule_source(MODULE_TOPOLOGY_PUBLIC_RULE_SOURCE);
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        MODULE_TOPOLOGY_PUBLIC_RULE_SOURCE,
    );
    write_module_topology_fixture_files(root);

    let case_root = root.join(".polint/tests/rules/module_relationships/basic");
    write_file(
        &case_root.join("polint-test.toml"),
        r#"
rule = "local/module-relationships-public"
paths = ["src/**"]

[[expect.diagnostic]]
rule_id = "local/module-relationships-public"
file = "<workspace>"
severity = "warn"
message_contains = "public relationship facts remain available"
"#,
    );
    write_module_topology_fixture_files(&case_root);
}

const MODULE_TOPOLOGY_PUBLIC_RULE_SOURCE: &str = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/module-relationships-public",
    description = "Reads public relationship facts without topology internals.",
    severity = "warn"
)]
fn module_relationships_public(
    ctx: &mut RuleCtx<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
) -> RuleResult {
    let resolved_count = resolved.iter().count();
    let unresolved_count = resolved
        .iter()
        .filter(|import| {
            !matches!(
                import.status,
                ResolutionStatus::Resolved | ResolutionStatus::External
            )
        })
        .count();
    let edge_count = graph.edges().len();
    if resolved_count == 0 && edge_count == 0 {
        return Ok(());
    }

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "public relationship facts remain available",
        )
        .with_evidence("resolved_imports", resolved_count.to_string())
        .with_evidence("unresolved_imports", unresolved_count.to_string())
        .with_evidence("module_edges", edge_count.to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![module_relationships_public()])
}
"#;

fn write_module_topology_fixture_files(root: &Path) {
    write_file(
        &root.join("package.json"),
        r#"{"name":"module-topology-public-fixture","private":true,"type":"module"}"#,
    );
    write_file(
        &root.join("tsconfig.json"),
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@domain/*": ["src/domain/*"]
    }
  }
}
"#,
    );
    write_file(
        &root.join("src/domain/model.ts"),
        r#"export const model = "domain";"#,
    );
    write_file(
        &root.join("src/ui/view.ts"),
        r#"import { model } from "../domain/model";
import { missing } from "./missing";

export const view = `${model}:${missing}`;
"#,
    );
}

fn write_semantic_index_public_rule_repo(root: &Path) {
    write_external_symbol_rule_repo(
        root,
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/semantic-public-probe",
    description = "Reads public symbols and references after semantic deepening.",
    severity = "warn"
)]
fn semantic_public_probe(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    let symbol_count = symbols.iter().count();
    let reference_count = references.iter().count();
    if symbol_count == 0 && reference_count == 0 {
        return Ok(());
    }

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "public symbol/reference facts remain available",
        )
        .with_evidence("symbols", symbol_count.to_string())
        .with_evidence("references", reference_count.to_string())
        .with_evidence("unresolved", references.unresolved().count().to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![semantic_public_probe()])
}
"#,
    );
    write_file(
        &root.join("src/app.ts"),
        r#"import { handler } from "./lib";

export function run() {
  return handler();
}
"#,
    );
    write_file(
        &root.join("src/lib.ts"),
        r#"export function handler() {
  return "ok";
}
"#,
    );
    write_file(
        &root.join(".polint/tests/rules/semantic_public/basic/polint-test.toml"),
        r#"
rule = "local/semantic-public-probe"
paths = ["src/**"]

[[expect.diagnostic]]
rule_id = "local/semantic-public-probe"
file = "<workspace>"
severity = "warn"
message_contains = "public symbol/reference facts remain available"
"#,
    );
    write_file(
        &root.join(".polint/tests/rules/semantic_public/basic/src/app.ts"),
        r#"import { handler } from "./lib";

export function run() {
  return handler();
}
"#,
    );
    write_file(
        &root.join(".polint/tests/rules/semantic_public/basic/src/lib.ts"),
        r#"export function handler() {
  return "ok";
}
"#,
    );
}

fn write_layer_cache_public_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/layer-cache-public-probe",
    description = "Reads cached fact views without exposing cache internals.",
    severity = "warn"
)]
fn layer_cache_public_probe(
    _ctx: &mut RuleCtx<'_>,
    imports: Imports<'_>,
    module_graph: ModuleGraphFacts<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
    file_metrics: FileMetrics<'_>,
    function_metrics: FunctionMetrics<'_>,
    complexity_metrics: ComplexityMetrics<'_>,
) -> RuleResult {
    let _observed_counts = (
        imports.iter().count(),
        module_graph.nodes().len(),
        module_graph.edges().len(),
        symbols.iter().count(),
        references.iter().count(),
        file_metrics.iter().count(),
        function_metrics.iter().count(),
        complexity_metrics.iter().count(),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![layer_cache_public_probe()])
}
"#,
    );
    write_file(
        &root.join("src/token.ts"),
        r#"export const token = "ok";
"#,
    );
    write_file(
        &root.join("src/app.ts"),
        r#"import { token } from "./token";

export function answer(input: number) {
  const localValue = token;
  return `${localValue}:${input + 1}`;
}

export const value = answer(41);
"#,
    );
}

fn assert_layer_cache_public_json_is_private(public_json: &str) {
    for marker in INTERNAL_LAYER_CACHE_PUBLIC_MARKERS {
        assert!(
            !public_json.contains(marker),
            "public check JSON must not leak layer-cache marker `{marker}`:\n{public_json}"
        );
    }
}

fn assert_layer_cache_public_surfaces_are_private() {
    let root = repo_root();
    let mut public_surface = String::new();
    for path in [
        root.join("crates/polint/src/lib.rs"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&source_tree_text(&path));
    }

    for marker in INTERNAL_LAYER_CACHE_PUBLIC_MARKERS {
        assert!(
            !public_surface.contains(marker),
            "public crate-root/CLI/SDK/runner source must not expose layer-cache marker `{marker}`"
        );
    }
}

fn assert_layer_cache_cli_help_is_private() {
    let help_outputs = [
        polint_help(&["--help"]),
        polint_help(&["check", "--help"]),
        polint_help(&["cache", "--help"]),
        polint_help(&["cache", "status", "--help"]),
    ];

    for help in help_outputs {
        let normalized = help.to_lowercase();
        for marker in [
            "layer cache",
            "cache stats",
            "provider output",
            "provider outputs",
            "dependency index",
            "invalidation",
            "verified reuse",
            "invalid evicted",
        ] {
            assert!(
                !normalized.contains(marker),
                "public CLI help must not expose layer-cache internals `{marker}`:\n{help}"
            );
        }
    }
}

fn source_tree_text(path: &Path) -> String {
    if path.is_file() {
        return fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("read source file {}: {error}", path.display()));
    }

    let mut files = Vec::new();
    collect_rust_files(path, &mut files);
    files.sort();
    files
        .into_iter()
        .map(|file| {
            fs::read_to_string(&file)
                .unwrap_or_else(|error| panic!("read source file {}: {error}", file.display()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn public_surface_text(path: &Path) -> String {
    if path.is_file() {
        return fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("read public file {}: {error}", path.display()));
    }

    let mut files = Vec::new();
    collect_public_surface_files(path, &mut files);
    files.sort();
    files
        .into_iter()
        .map(|file| {
            fs::read_to_string(&file)
                .unwrap_or_else(|error| panic!("read public file {}: {error}", file.display()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn collect_public_surface_files(path: &Path, files: &mut Vec<PathBuf>) {
    for entry in
        fs::read_dir(path).unwrap_or_else(|error| panic!("read dir {}: {error}", path.display()))
    {
        let path = entry
            .unwrap_or_else(|error| panic!("read dir entry under {}: {error}", path.display()))
            .path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|name| name == "architecture-review")
            {
                continue;
            }
            collect_public_surface_files(&path, files);
        } else if path.extension().is_some_and(|extension| {
            matches!(
                extension.to_string_lossy().as_ref(),
                "json" | "md" | "rs" | "toml" | "txt"
            )
        }) {
            files.push(path);
        }
    }
}

fn collect_rust_files(path: &Path, files: &mut Vec<PathBuf>) {
    for entry in
        fs::read_dir(path).unwrap_or_else(|error| panic!("read dir {}: {error}", path.display()))
    {
        let path = entry
            .unwrap_or_else(|error| panic!("read dir entry under {}: {error}", path.display()))
            .path();
        if path.is_dir() {
            collect_rust_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

fn write_plan_capability_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/needs-imports",
    description = "Needs import facts.",
    severity = "warn"
)]
fn needs_imports(_ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    let _import_count = imports.iter().count();
    Ok(())
}

#[polint::rule(
    id = "local/needs-cfg",
    description = "Needs CFG facts.",
    severity = "warn"
)]
fn needs_cfg(_ctx: &mut RuleCtx<'_>, _cfg: Cfg<'_>) -> RuleResult {
    _ctx.warn(
        &Span::point(FileId::from_raw(0), 1, 1),
        "this should not run while cfg is unsupported",
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![needs_imports(), needs_cfg()])
}
"#,
    );
    write_file(
        &root.join("src/component.ts"),
        r#"import { token } from "./token";

export const value = token;
"#,
    );
    write_file(&root.join("src/token.ts"), r#"export const token = "ok";"#);
}

fn write_routes_rule_repo(root: &Path) {
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["app/**", "cmd/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join("go.mod"),
        "module example.com/routed\n\ngo 1.22\n\nrequire github.com/gin-gonic/gin v1.0.0\n\nreplace github.com/gin-gonic/gin => ./stubs/gin\n",
    );
    write_file(
        &root.join("stubs/gin/go.mod"),
        "module github.com/gin-gonic/gin\n\ngo 1.22\n",
    );
    write_file(
        &root.join("stubs/gin/gin.go"),
        r#"package gin

type Context struct{}

type HandlerFunc func(*Context)

type IRoutes interface {
	Use(...HandlerFunc) IRoutes
	GET(string, ...HandlerFunc) IRoutes
	POST(string, ...HandlerFunc) IRoutes
}

type RouterGroup struct{ Handlers []HandlerFunc }

func (group *RouterGroup) Use(middleware ...HandlerFunc) IRoutes { return group }

func (group *RouterGroup) Group(path string, handlers ...HandlerFunc) *RouterGroup { return group }

func (group *RouterGroup) GET(path string, handlers ...HandlerFunc) IRoutes { return group }

func (group *RouterGroup) POST(path string, handlers ...HandlerFunc) IRoutes { return group }

type Engine struct{ RouterGroup }

func New() *Engine { return &Engine{} }
"#,
    );
    write_file(
        &root.join("app/app.go"),
        r#"package app

import "github.com/gin-gonic/gin"

type Server struct {
	Router *gin.Engine
	Auth   gin.HandlerFunc
}

func Authenticate() gin.HandlerFunc { return func(*gin.Context) {} }

func NewServer() *Server {
	return &Server{Router: gin.New(), Auth: Authenticate()}
}

func (s *Server) Routes() {
	s.Router.POST("/webhook", s.webhook)
	api := s.Router.Group("/api")
	api.Use(s.Auth)
	api.POST("/items", decorate(s.create))
	api.GET("/items", s.list)
}

func decorate(handler gin.HandlerFunc) gin.HandlerFunc { return handler }

func (s *Server) webhook(c *gin.Context) {}

func (s *Server) create(c *gin.Context) {}

func (s *Server) list(c *gin.Context) {}
"#,
    );
    write_file(
        &root.join("cmd/server/main.go"),
        r#"package main

import "example.com/routed/app"

func main() {
	s := app.NewServer()
	s.Routes()
}
"#,
    );
    write_file(
        &root.join(".polint/models/routes.toml"),
        r#"
[[go_route]]
framework = "local"
role = "passthrough"
function = "example.com/routed/app.decorate"
argument = 0
"#,
    );
    write_phase41_rule_pack(
        root,
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::mutating_routes_require_auth(), rule::optional_routes()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/mutating-routes-require-auth", description = "Mutating routes require authentication", severity = "error")]
pub(crate) fn mutating_routes_require_auth(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    routes: Routes<'_>,
) -> RuleResult {
    for route in routes.http().filter(|route| route.method != "GET") {
        let (Some(file), Some(span)) = (route.file, route.span) else {
            continue;
        };
        let handler = route
            .handlers()
            .filter_map(|handler| handler.function)
            .filter_map(|id| functions.iter().find(|function| function.id == id))
            .map(|function| function.name.clone())
            .collect::<Vec<_>>()
            .join(",");
        let auth = route
            .middleware()
            .find(|middleware| middleware.name.ends_with(".Authenticate"));
        let diagnostic = match auth {
            Some(auth) => Diagnostic::warning(
                ctx.rule_id(),
                ctx.file_path(file),
                span.diagnostic_range(),
                format!("{} {} is authenticated", route.method, route.path),
            )
            .with_evidence("auth_field", auth.field.unwrap_or("")),
            None => Diagnostic::error(
                ctx.rule_id(),
                ctx.file_path(file),
                span.diagnostic_range(),
                format!("{} {} does not require authentication", route.method, route.path),
            ),
        };
        ctx.report(
            diagnostic
                .with_evidence("handler", handler)
                .with_evidence("complete", (route.path_complete && route.middleware_complete).to_string()),
        );
    }
    Ok(())
}

#[polint::rule(id = "local/optional-routes", description = "Optional routes", severity = "warn")]
pub(crate) fn optional_routes(ctx: &mut RuleCtx<'_>, routes: Option<Routes<'_>>) -> RuleResult {
    let message = match routes {
        Some(routes) => format!("routes available: {}", routes.http().count()),
        None => "routes unavailable".to_string(),
    };
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        message,
    ));
    Ok(())
}
"#,
    );
}

fn write_dataflow_rule_repo(root: &Path) {
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["app/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join("go.mod"),
        "module example.com/flows\n\ngo 1.22\n\nrequire (\n\tgithub.com/gin-gonic/gin v1.0.0\n\tgorm.io/gorm v1.0.0\n)\n\nreplace github.com/gin-gonic/gin => ./stubs/gin\n\nreplace gorm.io/gorm => ./stubs/gorm\n",
    );
    write_file(
        &root.join("stubs/gin/go.mod"),
        "module github.com/gin-gonic/gin\n\ngo 1.22\n",
    );
    write_file(
        &root.join("stubs/gin/gin.go"),
        r#"package gin

type Context struct{}

func (c *Context) Query(key string) string { return "" }
"#,
    );
    write_file(
        &root.join("stubs/gorm/go.mod"),
        "module gorm.io/gorm\n\ngo 1.22\n",
    );
    write_file(
        &root.join("stubs/gorm/gorm.go"),
        r#"package gorm

type DB struct{}

func (db *DB) Raw(sql string, values ...interface{}) *DB { return db }
"#,
    );
    write_file(
        &root.join("app/store.go"),
        r#"package app

import (
	"fmt"

	"github.com/gin-gonic/gin"
	"gorm.io/gorm"
)

type Store struct{ db *gorm.DB }

func (s *Store) find(name string) {
	s.db.Raw(fmt.Sprintf("SELECT * FROM items WHERE name = '%s'", name))
}

func (s *Store) findBound(name string) {
	s.db.Raw("SELECT * FROM items WHERE name = ?", name)
}

func (s *Store) findEscaped(name string) {
	s.db.Raw("SELECT * FROM items WHERE name = '" + name + "'")
}

func escape(value string) string { return value }

func (s *Store) Search(c *gin.Context) {
	name := c.Query("name")
	s.find(name)
	s.findBound(name)
	s.findEscaped(escape(name))
}
"#,
    );
    write_file(
        &root.join(".polint/models/flows.toml"),
        r#"
[[go_flow_sanitizer]]
function = "example.com/flows/app.escape"
"#,
    );
    write_phase41_rule_pack(
        root,
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::request_to_sql()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/request-to-sql", description = "Request data must not build SQL text", severity = "error")]
pub(crate) fn request_to_sql(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let spec = FlowSpec::new()
        .source(FlowSource::model("http_request"))
        .sink(FlowSink::model("sql"))
        .untracked(FlowValueKind::Context)
        .untracked(FlowValueKind::Number);
    let answer = flow.flows(&spec);
    for found in &answer.flows {
        ctx.report(
            found
                .diagnostic(ctx.rule_id(), format!("request data builds SQL text in {}", found.sink.function))
                .with_evidence("source_function", found.source.function.clone()),
        );
    }
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        format!("complete: {}", answer.is_complete()),
    ));
    Ok(())
}
"#,
    );
}

/// A web server in JavaScript whose handlers and routes are in different files,
/// with models of its own database, and a rule that reports what it is told.
fn write_ts_dataflow_rule_repo(root: &Path) {
    write_file(
        &root.join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**\"]\nexclude = []\n\n[rules]\npaths = [\".polint/rules\"]\n\n[languages.ts]\npackage_graphs = true\nloader = \"node\"\n",
    );
    write_file(
        &root.join("package.json"),
        r#"{"name":"server","version":"1.0.0","dependencies":{"label-text":"1.0.0"}}"#,
    );
    write_file(
        &root.join("node_modules/label-text/package.json"),
        r#"{"name":"label-text","version":"1.0.0","main":"index.js"}"#,
    );
    write_file(
        &root.join("node_modules/label-text/index.js"),
        "exports.label = function label(text) { return \"item \" + text; };\n",
    );
    write_file(
        &root.join("src/labels.js"),
        r#"const db = require("some-database");
const { label } = require("label-text");

exports.labelled = function (req, res) {
  res.send(db.query(label(req.query.name)));
};
"#,
    );
    write_file(
        &root.join("src/handlers.js"),
        r#"const db = require("some-database");
const { clean } = require("some-package");

function find(name) {
  return db.query("SELECT * FROM items WHERE name = '" + name + "'");
}

exports.search = function (req, res) {
  res.send(find(req.query.name));
};

exports.quoted = function (req, res) {
  res.send(db.query("SELECT * FROM items WHERE id = " + Number(req.query.id)));
};

exports.cleaned = function (req, res) {
  res.send(db.query(clean(req.query.name)));
};
"#,
    );
    write_file(
        &root.join("src/koa.js"),
        r#"const db = require("some-database");

exports.search = async (ctx) => {
  ctx.body = await db.query(ctx.query.name);
};
"#,
    );
    write_file(
        &root.join("src/routes.js"),
        r#"const express = require("express");
const handlers = require("./handlers");

const app = express();
app.get("/search", handlers.search);
app.get("/quoted", handlers.quoted);
app.get("/cleaned", handlers.cleaned);
"#,
    );
    write_file(
        &root.join(".polint/models/flows.toml"),
        r#"
[[ts_flow_sink]]
kind = "sql"
function = "some-database#query"
arguments = [0]

[[ts_flow_sink]]
kind = "sql"
function = "some-database#raw"
argument = 0
"#,
    );
    write_phase41_rule_pack(
        root,
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::request_to_sql()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/request-to-sql", description = "Request data must not build SQL text", severity = "error")]
pub(crate) fn request_to_sql(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let spec = FlowSpec::new()
        .source(FlowSource::model("http_request"))
        .sink(FlowSink::model("sql"));
    let answer = flow.flows(&spec);
    for found in &answer.flows {
        ctx.report(found.diagnostic(ctx.rule_id(), format!("request data builds SQL text in {}", found.sink.function)));
    }
    let mut unknowns = answer.unknowns.iter().map(|unknown| match unknown {
        FlowUnknown::LeavesProgram { function, callee: Some(callee), .. } => format!("{function} into {callee}"),
        FlowUnknown::UnknownOrigin { function, line } => format!("{function} line {line} from an unknown origin"),
        other => format!("{other:?}"),
    }).collect::<Vec<_>>();
    unknowns.sort();
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        format!("complete: {}; {}", answer.is_complete(), unknowns.join("; ")),
    ));
    Ok(())
}
"#,
    );
}

fn write_typed_go_views_rule_repo(root: &Path, with_module: bool) {
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    if with_module {
        write_file(
            &root.join("go.mod"),
            "module example.com/views\n\ngo 1.22\n",
        );
    }
    write_phase41_rule_pack(
        root,
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![
        rule::handlers_reach_admin_gate(),
        rule::db_constructors(),
        rule::optional_types(),
    ])
}
"#,
        r#"use polint::sdk::prelude::*;

fn algorithm_name(algorithm: CallEdgeAlgorithm) -> &'static str {
    match algorithm {
        CallEdgeAlgorithm::Static => "static",
        CallEdgeAlgorithm::VariableTypeAnalysis => "vta",
        CallEdgeAlgorithm::ClassHierarchy => "cha",
        _ => "other",
    }
}

#[polint::rule(id = "local/handlers-reach-admin-gate", description = "Handlers reach the admin gate", severity = "error")]
pub(crate) fn handlers_reach_admin_gate(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    let Some(gate) = functions.iter().find(|function| function.name == "requireAdmin") else {
        return Ok(());
    };
    let walk = CallGraphWalk::new(4).with_min_precision(CallEdgePrecision::SetupAware);
    for handler in functions.iter().filter(|function| function.name.starts_with("Handle")) {
        let range = handler.span.diagnostic_range();
        let file = ctx.file_path(handler.file);
        let diagnostic = match graph.reachable(handler.id, walk).path_to(gate.id) {
            Some(path) => Diagnostic::warning(
                ctx.rule_id(),
                file,
                range,
                format!("{} reaches requireAdmin", handler.name),
            )
            .with_evidence(
                "path",
                path.iter()
                    .map(|edge| algorithm_name(edge.algorithm))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            None => Diagnostic::error(
                ctx.rule_id(),
                file,
                range,
                format!("{} does not reach requireAdmin", handler.name),
            ),
        };
        ctx.report(diagnostic);
    }
    Ok(())
}

#[polint::rule(id = "local/db-constructors", description = "Constructors that take a database", severity = "warn")]
pub(crate) fn db_constructors(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    types: GoTypes<'_>,
) -> RuleResult {
    for function in functions.iter().filter(|function| function.name.starts_with("New")) {
        for parameter in types.parameters(function.id) {
            if !parameter.type_name.ends_with(".DB") {
                continue;
            }
            let fields = types
                .fields_of("example.com/views/src.Repo")
                .map(|field| match field.tag {
                    Some(tag) => format!("{}:{}:{tag}", field.name, field.type_name),
                    None => format!("{}:{}", field.name, field.type_name),
                })
                .collect::<Vec<_>>()
                .join(";");
            let implementers = types
                .implementers("example.com/views/src.Store")
                .map(|implementation| implementation.type_name)
                .collect::<Vec<_>>()
                .join(",");
            ctx.report(
                Diagnostic::warning(
                    ctx.rule_id(),
                    ctx.file_path(function.file),
                    function.span.diagnostic_range(),
                    format!("{} takes {} as {}", function.name, parameter.type_name, parameter.name),
                )
                .with_evidence("repo_fields", fields)
                .with_evidence("store_implementers", implementers),
            );
        }
    }
    Ok(())
}

#[polint::rule(id = "local/optional-types", description = "Optional Go types", severity = "warn")]
pub(crate) fn optional_types(ctx: &mut RuleCtx<'_>, types: Option<GoTypes<'_>>) -> RuleResult {
    let message = match types {
        Some(types) => format!("go types available: {} fields", types.fields().count()),
        None => "go types unavailable".to_string(),
    };
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        message,
    ));
    Ok(())
}
"#,
    );
    write_file(
        &root.join("src/app.go"),
        r#"package src

import "fmt"

type DB struct{ dsn string }

type Store interface{ Save(id string) error }

type Repo struct {
	db    *DB
	Label string `json:"label"`
}

func NewRepo(db *DB, label string) *Repo { return &Repo{db: db, Label: label} }

func (r *Repo) Save(id string) error {
	requireAdmin(id)
	return nil
}

func requireAdmin(id string) { fmt.Println(id) }

func list() []string { return nil }

func HandleSave(store Store, id string) error { return store.Save(id) }

func HandleList() []string { return list() }

func Wire() error { return HandleSave(NewRepo(&DB{}, "x"), "1") }
"#,
    );
}

fn write_ts_call_graph_rule_repo(root: &Path) {
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        root,
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::handlers_reach_admin_gate()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/handlers-reach-admin-gate", description = "Handlers reach the admin gate", severity = "error")]
pub(crate) fn handlers_reach_admin_gate(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    let Some(gate) = functions.iter().find(|function| function.name == "requireAdmin") else {
        return Ok(());
    };
    let walk = CallGraphWalk::new(4).with_min_precision(CallEdgePrecision::SetupAware);
    for handler in functions.iter().filter(|function| function.name.starts_with("handle")) {
        let reaches = graph.reachable(handler.id, walk).path_to(gate.id).is_some();
        let verb = if reaches { "reaches" } else { "does not reach" };
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            ctx.file_path(handler.file),
            handler.span.diagnostic_range(),
            format!("{} {verb} requireAdmin", handler.name),
        ));
    }
    Ok(())
}
"#,
    );
    write_file(
        &root.join("src/gate.ts"),
        "export const requireAdmin = (id: string): void => {\n  console.log(id);\n};\n",
    );
    write_file(
        &root.join("src/index.ts"),
        "export { requireAdmin } from \"./gate\";\n",
    );
    write_file(
        &root.join("src/handlers.ts"),
        r#"import { requireAdmin } from "./index";

const audit = (id: string): void => {
  requireAdmin(id);
};

export function handleSave(id: string): void {
  requireAdmin(id);
}

export function handleAudit(id: string): void {
  audit(id);
}

export function handleList(): string[] {
  return [];
}
"#,
    );
}

fn write_ts_refined_call_graph_rule_repo(root: &Path) {
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        root,
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::handlers_reach_gates(), rule::handlers_reach_gates_exactly()])
}
"#,
        r#"use polint::sdk::prelude::*;

fn precision_name(precision: CallEdgePrecision) -> &'static str {
    match precision {
        CallEdgePrecision::Exact => "exact",
        CallEdgePrecision::SetupAware => "setup_aware",
        CallEdgePrecision::Conservative => "conservative",
        _ => "heuristic",
    }
}

fn report_gates(
    ctx: &mut RuleCtx<'_>,
    functions: &Functions<'_>,
    graph: CallGraph<'_>,
    walk: CallGraphWalk,
) {
    let gates = functions
        .iter()
        .filter(|function| function.name.starts_with("require"))
        .collect::<Vec<_>>();
    for handler in functions.iter().filter(|function| function.name.starts_with("handle")) {
        let reach = graph.reachable(handler.id, walk);
        for gate in &gates {
            let Some(path) = reach.path_to(gate.id) else {
                continue;
            };
            let weakest = path
                .iter()
                .map(|edge| edge.precision)
                .max()
                .map_or("none", precision_name);
            ctx.report(
                Diagnostic::warning(
                    ctx.rule_id(),
                    ctx.file_path(handler.file),
                    handler.span.diagnostic_range(),
                    format!("{} reaches {}", handler.name, gate.name),
                )
                .with_evidence("weakest", weakest),
            );
        }
    }
}

#[polint::rule(id = "local/handlers-reach-gates", description = "Handlers reach the gates", severity = "warn")]
pub(crate) fn handlers_reach_gates(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    report_gates(ctx, &functions, graph, CallGraphWalk::new(4));
    Ok(())
}

#[polint::rule(id = "local/handlers-reach-gates-exactly", description = "Handlers reach the gates exactly", severity = "warn")]
pub(crate) fn handlers_reach_gates_exactly(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    let walk = CallGraphWalk::new(4).with_min_precision(CallEdgePrecision::Exact);
    report_gates(ctx, &functions, graph, walk);
    Ok(())
}
"#,
    );
    write_file(
        &root.join("src/gate.ts"),
        r#"export function requireAdmin(id: string): void {
  console.log(id);
}

export function requireOwner(id: string): void {
  console.log(id);
}
"#,
    );
    write_file(
        &root.join("src/policy.ts"),
        r#"import { requireAdmin } from "./gate";

export const policy = { check: requireAdmin };
"#,
    );
    write_file(
        &root.join("src/handlers.ts"),
        r#"import { requireAdmin, requireOwner } from "./gate";
import { policy } from "./policy";

function withId(id: string, next: (value: string) => void): void {
  next(id);
}

function runCheck(check: (value: string) => void, id: string): void {
  check(id);
}

export function handleCallback(id: string): void {
  withId(id, (value) => requireAdmin(value));
}

export function handleParameter(id: string): void {
  runCheck(requireOwner, id);
}

export function handleImport(id: string): void {
  policy.check(id);
}

export function handleEither(id: string, admin: boolean): void {
  const check = admin ? requireAdmin : requireOwner;
  check(id);
}
"#,
    );
}

fn write_symbol_capability_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/needs-references",
    description = "Needs reference facts.",
    severity = "warn"
)]
fn needs_references(ctx: &mut RuleCtx<'_>, references: References<'_>) -> RuleResult {
    let reference_count = references.iter().count();
    if reference_count > 0 {
        ctx.report(
            Diagnostic::warning(
                ctx.rule_id(),
                "<workspace>",
                DiagnosticRange::point(1, 1),
                "symbol reference rule ran with provider facts",
            )
            .with_evidence("reference_count", reference_count.to_string()),
        );
    }
    Ok(())
}

#[polint::rule(
    id = "local/supported-imports",
    description = "Reports after supported import facts.",
    severity = "warn"
)]
fn supported_imports(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    let _import_count = imports.iter().count();
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        "supported rule ran after provider diagnostics",
    ));
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![needs_references(), supported_imports()])
}
"#,
    );
    write_file(
        &root.join("src/component.ts"),
        r#"import { token } from "./token";

export const value = token;
"#,
    );
    write_file(&root.join("src/token.ts"), r#"export const token = "ok";"#);
}

fn write_control_flow_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["*.go"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join("go.mod"),
        "module example.com/guarded\n\ngo 1.24\n",
    );
    write_file(
        &root.join("app.go"),
        r#"package guarded

func CheckAccess() error { return nil }

func SaveRecord() {}

func handler() error {
	if err := CheckAccess(); err != nil {
		return err
	}
	SaveRecord()
	return nil
}
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/guard-outcomes",
    description = "Report guard outcomes.",
    severity = "error"
)]
fn guard_outcomes(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>) -> RuleResult {
    let mut query = GuardQuery::new(
        EventPattern::call("SaveRecord"),
        GuardPattern::call_any(["CheckAccess"]),
    );
    query.require_checked_error = true;
    for result in control.guard_outcomes(query) {
        if let Some(diagnostic) = result.diagnostic(ctx.rule_id(), "guard outcome") {
            ctx.report(diagnostic);
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![guard_outcomes()])
}
"#,
    );
}

fn write_narrow_scope_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]

[[rules.config]]
id = "local/needs-references-narrow"
files = ["src/component.ts"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/needs-references-narrow",
    description = "Needs reference facts but reports on one file.",
    severity = "warn"
)]
fn needs_references_narrow(ctx: &mut RuleCtx<'_>, references: References<'_>) -> RuleResult {
    let _ = references.iter().count();
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![needs_references_narrow()])
}
"#,
    );
    write_file(
        &root.join("src/component.ts"),
        r#"import { token } from "./token";

export const value = token;
"#,
    );
    write_file(&root.join("src/token.ts"), r#"export const token = "ok";"#);
}

fn write_symbol_reference_cache_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/stable-symbol-reference",
    description = "Reports stable symbol and reference IDs.",
    severity = "warn"
)]
fn stable_symbol_reference(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    let Some(symbol) = symbols.by_name("answer").next() else {
        return Ok(());
    };
    let Some(reference) = references.to(symbol.id).next() else {
        return Ok(());
    };
    let Some(file) = reference.file else {
        return Ok(());
    };

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            ctx.file_path(file),
            DiagnosticRange::point(1, 1),
            "stable symbol/reference evidence",
        )
        .with_evidence("symbol_name", symbol.name.clone())
        .with_evidence("symbol_kind", format!("{:?}", symbol.kind))
        .with_evidence("symbol_precision", format!("{:?}", symbol.precision))
        .with_evidence("symbol_id", symbol.id.0.to_string())
        .with_evidence("reference_id", reference.id.0.to_string())
        .with_evidence(
            "reference_target",
            reference
                .target
                .map(|target| target.0.to_string())
                .unwrap_or_else(|| "none".to_string()),
        )
        .with_evidence("reference_status", format!("{:?}", reference.status))
        .with_evidence("reference_precision", format!("{:?}", reference.precision)),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![stable_symbol_reference()])
}
"#,
    );
    write_file(
        &root.join("src/component.ts"),
        r#"export function answer(input: number) {
  return input + 1;
}

export const value = answer(41);
"#,
    );
}

fn write_go_symbol_setup_missing_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/go-symbols",
    description = "Reads Go symbols and references.",
    severity = "warn"
)]
fn go_symbols(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    let _fact_count = symbols.iter().count() + references.iter().count();
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        "this rule should be blocked by Go setup-missing support",
    ));
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![go_symbols()])
}
"#,
    );
    write_file(
        &root.join("src/main.go"),
        r#"package main

func Build() string {
	return "ok"
}

func main() {
	_ = Build()
}
"#,
    );
}

fn assert_public_symbol_rule_source(source: &str) {
    assert!(
        source.contains("use polint::sdk::prelude::*;"),
        "external rule must import the public SDK prelude only:\n{source}"
    );
    assert!(
        source.contains("Symbols<'_>") || source.contains("References<'_>"),
        "external rule must request typed symbol/reference facts through its signature:\n{source}"
    );
    for forbidden in [
        concat!("polint::", "core"),
        concat!("polint::", "go"),
        concat!("polint::", "ts"),
        concat!("oxc", "_"),
        concat!("Go", "Symbol"),
        concat!("Go", "Sidecar"),
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !source.contains(forbidden),
            "external rule source must not depend on internal API `{forbidden}`:\n{source}"
        );
    }
}

fn write_external_symbol_rule_repo(root: &Path, rule_source: &str) {
    assert_public_symbol_rule_source(rule_source);
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(&root.join(".polint/rules/src/main.rs"), rule_source);
}

fn write_external_ts_symbol_reference_rule_repo(root: &Path) {
    write_external_symbol_rule_repo(
        root,
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

fn diagnostic_file(ctx: &RuleCtx<'_>, file: Option<FileId>) -> String {
    file.map(|file| ctx.file_path(file))
        .unwrap_or_else(|| "<workspace>".to_string())
}

fn reference_target(reference: &ReferenceFact) -> String {
    reference
        .target
        .map(|target| target.0.to_string())
        .unwrap_or_else(|| "none".to_string())
}

fn report_symbol(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    case: &str,
    symbol: &SymbolFact,
    extra_label: &str,
    extra_value: String,
) {
    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            diagnostic_file(ctx, symbol.file),
            DiagnosticRange::point(1, 1),
            format!("public symbol SDK evidence: {case}"),
        )
        .with_evidence("case", case)
        .with_evidence("symbol_name", symbol.name.clone())
        .with_evidence("symbol_kind", format!("{:?}", symbol.kind))
        .with_evidence("symbol_precision", format!("{:?}", symbol.precision))
        .with_evidence("symbol_id", symbol.id.0.to_string())
        .with_evidence("symbol_stable_key", symbols.stable_key(symbol).to_string())
        .with_evidence(extra_label, extra_value),
    );
}

fn report_reference(
    ctx: &mut RuleCtx<'_>,
    references: References<'_>,
    case: &str,
    symbol: Option<&SymbolFact>,
    reference: &ReferenceFact,
) {
    let file = reference.file.or_else(|| symbol.and_then(|symbol| symbol.file));
    let symbol_name = symbol
        .map(|symbol| symbol.name.clone())
        .unwrap_or_else(|| "none".to_string());
    let symbol_kind = symbol
        .map(|symbol| format!("{:?}", symbol.kind))
        .unwrap_or_else(|| "none".to_string());
    let symbol_precision = symbol
        .map(|symbol| format!("{:?}", symbol.precision))
        .unwrap_or_else(|| "none".to_string());
    let symbol_id = symbol
        .map(|symbol| symbol.id.0.to_string())
        .unwrap_or_else(|| "none".to_string());

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            diagnostic_file(ctx, file),
            DiagnosticRange::point(1, 1),
            format!("public reference SDK evidence: {case}"),
        )
        .with_evidence("case", case)
        .with_evidence("symbol_name", symbol_name)
        .with_evidence("symbol_kind", symbol_kind)
        .with_evidence("symbol_precision", symbol_precision)
        .with_evidence("symbol_id", symbol_id)
        .with_evidence("reference_name", reference.name.clone())
        .with_evidence("reference_kind", format!("{:?}", reference.kind))
        .with_evidence("reference_precision", format!("{:?}", reference.precision))
        .with_evidence("reference_status", format!("{:?}", reference.status))
        .with_evidence("reference_id", reference.id.0.to_string())
        .with_evidence("reference_target", reference_target(reference))
        .with_evidence(
            "reference_stable_key",
            references.stable_key(reference).to_string(),
        ),
    );
}

#[polint::rule(
    id = "local/ts-symbol-reference-public-sdk",
    description = "Reads TypeScript symbol and reference facts through public SDK views.",
    severity = "warn"
)]
fn ts_symbol_reference_public_sdk(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    if let Some(symbol) = symbols
        .by_name("answer")
        .find(|symbol| symbol.kind == SymbolKind::Function)
    {
        report_symbol(ctx, symbols, "ts-symbol:function", symbol, "definition_count", symbols.definitions(symbol.id).count().to_string());
        if let Some(reference) = references
            .to(symbol.id)
            .find(|reference| reference.kind == ReferenceKind::Call)
        {
            report_reference(ctx, references, "ts-reference:function-call", Some(symbol), reference);
        }
    }

    if let Some(symbol) = symbols
        .by_name("localValue")
        .find(|symbol| symbol.kind == SymbolKind::Variable)
    {
        report_symbol(ctx, symbols, "ts-symbol:local-variable", symbol, "definition_count", symbols.definitions(symbol.id).count().to_string());
        if let Some(reference) = references
            .to(symbol.id)
            .find(|reference| reference.kind == ReferenceKind::Read)
        {
            report_reference(ctx, references, "ts-reference:local-variable", Some(symbol), reference);
        }
    }

    let merge_symbols = symbols.by_name("MergeMe").collect::<Vec<_>>();
    if let Some(symbol) = merge_symbols.first().copied() {
        let declaration_count = merge_symbols
            .iter()
            .map(|symbol| symbols.definitions(symbol.id).count())
            .sum::<usize>();
        if declaration_count >= 2 || merge_symbols.len() >= 2 {
            report_symbol(
                ctx,
                symbols,
                "ts-symbol:declaration-merge",
                symbol,
                "declaration_count",
                declaration_count.max(merge_symbols.len()).to_string(),
            );
        }
    }

    if let Some(reference) = references.iter().find(|reference| {
        reference.name == "importedToken"
            && reference.kind == ReferenceKind::Import
            && reference.precision == SymbolPrecision::ModuleLinked
    }) {
        let symbol = reference.target.and_then(|target| symbols.get(target));
        report_reference(ctx, references, "ts-reference:module-import", symbol, reference);
    }

    if let Some(reference) = references
        .unresolved()
        .find(|reference| reference.name == "missingGlobal")
    {
        report_reference(ctx, references, "ts-reference:unresolved-global", None, reference);
    }

    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![ts_symbol_reference_public_sdk()])
}
"#,
    );
    write_file(
        &root.join("src/tokens.ts"),
        r#"export const token = "ok";
"#,
    );
    write_file(
        &root.join("src/component.ts"),
        r#"import { token as importedToken } from "./tokens";

export interface MergeMe {
  first: string;
}

export interface MergeMe {
  second: string;
}

export function answer(input: number) {
  let localValue = importedToken;
  return missingGlobal + localValue.length;
}

export const value = answer(41);
"#,
    );
}

fn write_external_go_symbol_reference_rule_repo(root: &Path) {
    write_external_symbol_rule_repo(
        root,
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

fn diagnostic_file(ctx: &RuleCtx<'_>, file: Option<FileId>) -> String {
    file.map(|file| ctx.file_path(file))
        .unwrap_or_else(|| "<workspace>".to_string())
}

fn reference_target(reference: &ReferenceFact) -> String {
    reference
        .target
        .map(|target| target.0.to_string())
        .unwrap_or_else(|| "none".to_string())
}

fn report_reference(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
    case: &str,
    symbol: &SymbolFact,
    reference: &ReferenceFact,
) {
    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            diagnostic_file(ctx, reference.file.or(symbol.file)),
            DiagnosticRange::point(1, 1),
            format!("public Go reference SDK evidence: {case}"),
        )
        .with_evidence("case", case)
        .with_evidence("symbol_name", symbol.name.clone())
        .with_evidence("symbol_kind", format!("{:?}", symbol.kind))
        .with_evidence("symbol_precision", format!("{:?}", symbol.precision))
        .with_evidence("symbol_id", symbol.id.0.to_string())
        .with_evidence("symbol_stable_key", symbols.stable_key(symbol).to_string())
        .with_evidence("reference_name", reference.name.clone())
        .with_evidence("reference_kind", format!("{:?}", reference.kind))
        .with_evidence("reference_precision", format!("{:?}", reference.precision))
        .with_evidence("reference_status", format!("{:?}", reference.status))
        .with_evidence("reference_id", reference.id.0.to_string())
        .with_evidence("reference_target", reference_target(reference))
        .with_evidence(
            "reference_stable_key",
            references.stable_key(reference).to_string(),
        ),
    );
}

#[polint::rule(
    id = "local/go-symbol-reference-public-sdk",
    description = "Reads Go symbol and reference facts through public SDK views.",
    severity = "warn"
)]
fn go_symbol_reference_public_sdk(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    if let Some(symbol) = symbols
        .by_name("Build")
        .find(|symbol| symbol.kind == SymbolKind::Function)
    {
        if let Some(reference) = references
            .to(symbol.id)
            .find(|reference| reference.kind == ReferenceKind::Call)
        {
            report_reference(ctx, symbols, references, "go-reference:function-call", symbol, reference);
        }
    }

    if let Some(symbol) = symbols
        .by_name("Label")
        .find(|symbol| symbol.kind == SymbolKind::Method)
    {
        if let Some(reference) = references
            .to(symbol.id)
            .find(|reference| reference.kind == ReferenceKind::Call)
        {
            report_reference(ctx, symbols, references, "go-reference:method-call", symbol, reference);
        }
    }

    if let Some(symbol) = symbols
        .by_name("Name")
        .find(|symbol| symbol.kind == SymbolKind::Field)
    {
        if let Some(reference) = references
            .to(symbol.id)
            .find(|reference| reference.kind == ReferenceKind::MemberAccess)
        {
            report_reference(ctx, symbols, references, "go-reference:field-selector", symbol, reference);
        }
    }

    if let Some(symbol) = symbols
        .by_name("local")
        .find(|symbol| symbol.kind == SymbolKind::Variable)
    {
        if let Some(reference) = references
            .to(symbol.id)
            .find(|reference| reference.kind == ReferenceKind::Read)
        {
            report_reference(ctx, symbols, references, "go-reference:local-variable", symbol, reference);
        }
    }

    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![go_symbol_reference_public_sdk()])
}
"#,
    );
    write_file(
        &root.join("go.mod"),
        r#"module example.com/polint-symbols

go 1.24
"#,
    );
    write_file(
        &root.join("src/main.go"),
        r#"package app

type Widget struct {
	Name string
}

func Build(input string) string {
	local := input
	return local
}

func (w Widget) Label() string {
	return w.Name
}

func Use() string {
	w := Widget{Name: "ok"}
	local := Build(w.Label())
	return local + w.Name
}
"#,
    );
}

fn write_cache_capability_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/cache-capability",
    description = "Reads capability-gated facts.",
    severity = "warn"
)]
fn cache_capability(_ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    let _literal_count = literals.iter().count();
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![cache_capability()])
}
"#,
    );
    write_file(
        &root.join("src/component.tsx"),
        r##"export function Component() {
  return <div data-color="#fff">ok</div>;
}
"##,
    );
}

fn write_relationship_capability_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/relationships-available",
    description = "Reads relationship facts.",
    severity = "warn"
)]
fn relationships_available(
    ctx: &mut RuleCtx<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
) -> RuleResult {
    if resolved.iter().count() == 0 && graph.nodes().is_empty() && graph.edges().is_empty() {
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "relationship facts are available",
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![relationships_available()])
}
"#,
    );
    fs::create_dir_all(root.join("src")).unwrap();
}

fn write_go_relationship_setup_missing_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/go-relationships",
    description = "Reads Go relationship facts.",
    severity = "warn"
)]
fn go_relationships(ctx: &mut RuleCtx<'_>, resolved: ResolvedImports<'_>) -> RuleResult {
    let _ = resolved.iter().count();
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "<workspace>",
        DiagnosticRange::point(1, 1),
        "this rule should be blocked by setup-missing support",
    ));
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![go_relationships()])
}
"#,
    );
    write_file(
        &root.join("src/main.go"),
        r#"package main

import "example.com/project/pkg"

func main() {}
"#,
    );
}

fn write_module_relationship_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/unresolved-import",
    description = "Report imports that did not resolve.",
    severity = "warn"
)]
fn unresolved_import(
    ctx: &mut RuleCtx<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for import in resolved.iter() {
        if matches!(
            import.status,
            ResolutionStatus::Resolved | ResolutionStatus::External
        ) {
            continue;
        }

        let reason = import
            .reason
            .map(|reason| format!("{reason:?}"))
            .unwrap_or_else(|| "None".to_string());
        let mut alternatives = graph
            .nodes()
            .iter()
            .filter(|node| import.alternatives.contains(&node.id))
            .map(|node| node.label.clone())
            .collect::<Vec<_>>();
        alternatives.sort();
        let alternatives = alternatives.join(",");
        ctx.report(
            Diagnostic::warning(
                rule_id.clone(),
                ctx.file_path(import.from_file),
                DiagnosticRange::point(1, 1),
                "Import did not resolve.",
            )
            .with_evidence("status", format!("{:?}", import.status))
            .with_evidence("reason", reason)
            .with_evidence("alternatives", alternatives),
        );
    }
    Ok(())
}

#[polint::rule(
    id = "local/no-ui-to-domain",
    description = "Disallow UI files importing domain files.",
    severity = "error"
)]
fn no_ui_to_domain(ctx: &mut RuleCtx<'_>, graph: ModuleGraphFacts<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for edge in graph.edges() {
        let Some(source) = graph.nodes().iter().find(|node| node.id == edge.from) else {
            continue;
        };
        let Some(target) = graph.nodes().iter().find(|node| node.id == edge.to) else {
            continue;
        };
        if !source.label.starts_with("src/ui/") || !target.label.starts_with("src/domain/") {
            continue;
        }

        let file = source
            .file
            .map(|file| ctx.file_path(file))
            .unwrap_or_else(|| source.label.clone());
        ctx.report(
            Diagnostic::error(
                rule_id.clone(),
                file,
                DiagnosticRange::point(1, 1),
                "UI code must not import the domain layer directly.",
            )
            .with_evidence("source", source.label.clone())
            .with_evidence("target", target.label.clone())
            .with_evidence("status", format!("{:?}", graph.dependency_status(edge))),
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![unresolved_import(), no_ui_to_domain()])
}
"#,
    );
    write_file(
        &root.join("package.json"),
        r#"{"name":"relationship-fixture","private":true,"type":"module"}"#,
    );
    write_file(
        &root.join("tsconfig.json"),
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@domain/*": ["src/domain/*"]
    }
  }
}
"#,
    );
    write_file(
        &root.join("src/domain/model.ts"),
        r#"export const model = "domain";"#,
    );
    write_file(
        &root.join("src/ui/view.ts"),
        r#"import { model } from "../domain/model";
import { missing } from "./missing";

export const view = `${model}:${missing}`;
"#,
    );
    write_file(
        &root.join("src/ui/alias.ts"),
        r#"import { model } from "@domain/model";

export const aliasView = model;
"#,
    );
}

fn write_no_todo_rule_repo(root: &Path, require_reason: bool) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        &format!(
            r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]

[ignores]
require_reason = {require_reason}

[[rules.config]]
id = "local/no-todo-literals"
severity = "warn"
files = ["src/**/*.ts"]
"#
        ),
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/no-todo-literals",
    description = "Reject TODO string literals.",
    severity = "warn"
)]
fn no_todo_literals(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for literal in literals.iter() {
        let file = ctx.file_path(literal.file);
        if file_in_scope(ctx.options(), &file) && literal.value == "TODO" {
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                file,
                literal.span.diagnostic_range(),
                "TODO string literal is not allowed.",
            ));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![no_todo_literals()])
}
"#,
    );
}

fn write_metric_signal_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]

[[rules.config]]
id = "local/code-quality-signals"
severity = "warn"
files = ["src/**"]
max = 1
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/code-quality-signals",
    description = "Compose reusable file/function/complexity metric signals.",
    severity = "warn"
)]
fn code_quality_signals(
    ctx: &mut RuleCtx<'_>,
    files: FileMetrics<'_>,
    functions: FunctionMetrics<'_>,
    complexity: ComplexityMetrics<'_>,
) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    let max_complexity = ctx.options().max.unwrap_or(1);

    for file_metric in files.iter() {
        let file = ctx.file_path(file_metric.file);
        if file_in_scope(ctx.options(), &file) && file_metric.line_count > 4 {
            ctx.report(
                Diagnostic::warning(
                    rule_id.clone(),
                    file,
                    DiagnosticRange::point(1, 1),
                    "File is larger than the local quality signal threshold.",
                )
                .with_evidence("file_lines", file_metric.line_count.to_string())
                .with_evidence("functions", file_metric.function_count.to_string()),
            );
        }
    }

    for function_metric in functions.iter() {
        let file = ctx.file_path(function_metric.file);
        if file_in_scope(ctx.options(), &file) && function_metric.line_count > 4 {
            ctx.report(
                Diagnostic::warning(
                    rule_id.clone(),
                    file,
                    function_metric.span.diagnostic_range(),
                    "Function is larger than the local quality signal threshold.",
                )
                .with_evidence("function", function_metric.name.clone())
                .with_evidence("function_lines", function_metric.line_count.to_string()),
            );
        }
    }

    for metric in complexity.over(max_complexity) {
        let file = ctx.file_path(metric.file);
        if file_in_scope(ctx.options(), &file) {
            ctx.report(
                Diagnostic::warning(
                    rule_id.clone(),
                    file,
                    metric.span.diagnostic_range(),
                    "Function is over the local complexity signal threshold.",
                )
                .with_evidence("function", metric.name.clone())
                .with_evidence("complexity", metric.cyclomatic_complexity.to_string()),
            );
        }
    }

    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![code_quality_signals()])
}
"#,
    );
    write_file(
        &root.join("src/router.go"),
        r#"package app

func route(path string) string {
	if path == "/admin" {
		return "admin"
	}
	if path == "/health" {
		return "health"
	}
	return "public"
}
"#,
    );
    write_file(
        &root.join("src/panel.ts"),
        r#"export function label(value: string) {
  if (value === "admin") {
    return "Admin";
  }
  if (value === "health") {
    return "Health";
  }
  return value ? value : "Public";
}
"#,
    );
}

fn cache_json_file_names(root: &Path) -> BTreeSet<String> {
    let cache_dir = root.join(".polint/cache");
    let mut names = BTreeSet::new();
    collect_cache_json_file_names(&cache_dir, &cache_dir, &mut names);
    names
}

fn cache_json_paths(root: &Path) -> Vec<PathBuf> {
    let cache_dir = root.join(".polint/cache");
    let mut paths = Vec::new();
    collect_cache_json_paths(&cache_dir, &mut paths);
    paths.sort();
    paths
}

fn collect_cache_json_paths(current: &Path, paths: &mut Vec<PathBuf>) {
    if !current.exists() {
        return;
    }
    for entry in fs::read_dir(current).unwrap_or_else(|error| panic!("read cache dir: {error}")) {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_cache_json_paths(&path, paths);
        } else if path
            .extension()
            .is_some_and(|ext| ext == "json" || ext == "bin")
        {
            paths.push(path);
        }
    }
}

fn collect_cache_json_file_names(root: &Path, current: &Path, names: &mut BTreeSet<String>) {
    if !current.exists() {
        return;
    }
    for entry in fs::read_dir(current).unwrap_or_else(|error| panic!("read cache dir: {error}")) {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_cache_json_file_names(root, &path, names);
        } else if path
            .extension()
            .is_some_and(|ext| ext == "json" || ext == "bin")
        {
            let relative = path
                .strip_prefix(root)
                .unwrap_or_else(|_| panic!("cache path outside root: {}", path.display()));
            names.insert(relative.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[test]
fn init_creates_config() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success()
        .stdout(predicate::str::contains("Initialized polint config"));

    assert!(temp.path().join(".polint.toml").exists());
    assert!(temp.path().join(".polint/rules").exists());
    assert!(temp.path().join(".polint/rules/src").exists());
    assert!(temp.path().join(".polint/cache").exists());
    assert!(temp.path().join(".polint/output").exists());
    let nested_gitignore = fs::read_to_string(temp.path().join(".polint/.gitignore")).unwrap();
    assert!(nested_gitignore.contains("cache/"), "{nested_gitignore:?}");
    assert!(nested_gitignore.contains("output/"), "{nested_gitignore:?}");
    let toolchain = fs::read_to_string(temp.path().join("rust-toolchain.toml")).unwrap();
    assert!(toolchain.contains("channel = \"1.95\""), "{toolchain:?}");
}

#[test]
fn init_does_not_overwrite_existing_rust_toolchain() {
    let temp = tempfile::tempdir().unwrap();
    let tc = temp.path().join("rust-toolchain.toml");
    fs::write(
        &tc,
        "# sentinel-toolchain\n[toolchain]\nchannel = \"1.94.0\"\n",
    )
    .unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();

    assert_eq!(
        fs::read_to_string(&tc).unwrap(),
        "# sentinel-toolchain\n[toolchain]\nchannel = \"1.94.0\"\n"
    );
}

#[test]
fn init_does_not_overwrite_existing_config() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join(".polint.toml");
    fs::write(&config, "# sentinel\n[workspace]\ninclude = [\"src/**\"]\n").unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();

    assert!(temp.path().join(".polint/rules").exists());
    assert!(temp.path().join(".polint/rules/src").exists());
    assert!(temp.path().join(".polint/cache").exists());
    assert!(temp.path().join(".polint/output").exists());
    assert!(temp.path().join(".polint/.gitignore").exists());
    assert_eq!(
        fs::read_to_string(config).unwrap(),
        "# sentinel\n[workspace]\ninclude = [\"src/**\"]\n"
    );
    let toolchain = fs::read_to_string(temp.path().join("rust-toolchain.toml")).unwrap();
    assert!(toolchain.contains("channel = \"1.95\""), "{toolchain:?}");
}

#[test]
fn init_appends_cache_and_output_to_existing_polint_gitignore() {
    let temp = tempfile::tempdir().unwrap();
    let polint_dir = temp.path().join(".polint");
    fs::create_dir_all(&polint_dir).unwrap();
    fs::write(polint_dir.join(".gitignore"), "# keep\nother/\n").unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();

    let gi = fs::read_to_string(polint_dir.join(".gitignore")).unwrap();
    assert!(gi.contains("# keep"));
    assert!(gi.contains("other/"));
    assert!(gi.contains("cache/"));
    assert!(gi.contains("output/"));
}

#[test]
fn new_rule_creates_skeleton() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "go", "branch-error-paths"])
        .assert()
        .success();

    let manifest_path = temp.path().join(".polint/rules/Cargo.toml");
    assert!(
        manifest_path.exists(),
        "expected one pack manifest at .polint/rules/Cargo.toml"
    );
    let manifest = fs::read_to_string(manifest_path).unwrap();
    assert!(manifest.contains("default-features = false"));
    assert!(
        manifest.contains(r#"features = ["sdk"]"#),
        "generated rule pack should depend on thin sdk feature:\n{manifest}"
    );
    assert!(
        temp.path()
            .join(".polint/rules/src/branch_error_paths.rs")
            .exists()
    );
    assert!(temp.path().join(".polint/rules/src/main.rs").exists());
}

#[test]
fn new_rule_rejects_unsafe_rule_names_without_writing_outside_rules_dir() {
    for rule_name in ["../..", "nested/rule", "", "branch_error_paths"] {
        let temp = tempfile::tempdir().unwrap();

        polint_cmd()
            .current_dir(temp.path())
            .args(["new-rule", "go", rule_name])
            .assert()
            .failure()
            .stderr(predicate::str::contains("rule name must be"));

        assert!(
            !temp.path().join("Cargo.toml").exists(),
            "{rule_name:?} must not write Cargo.toml outside .polint/rules"
        );
        assert!(
            !temp.path().join("src/main.rs").exists(),
            "{rule_name:?} must not write src/main.rs outside .polint/rules"
        );
        assert!(
            !temp.path().join(".polint/rules/Cargo.toml").exists(),
            "{rule_name:?} must not write into .polint/rules directly"
        );
        assert!(
            !temp.path().join(".polint/rules/src/nested").exists(),
            "{rule_name:?} must not create stray module paths"
        );
        assert!(
            !temp
                .path()
                .join(".polint/rules/src/branch_error_paths.rs")
                .exists(),
            "{rule_name:?} must not create underscored module files"
        );
    }
}

#[test]
fn new_rule_rejects_existing_rule_without_overwriting_files() {
    let temp = tempfile::tempdir().unwrap();
    let rules = temp.path().join(".polint/rules");
    fs::create_dir_all(rules.join("src")).unwrap();
    let sentinel = "// sentinel module\n";
    fs::write(rules.join("src/demo.rs"), sentinel).unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "go", "demo"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("rule already exists"));

    assert_eq!(
        fs::read_to_string(rules.join("src/demo.rs")).unwrap(),
        sentinel
    );
}

#[cfg(unix)]
#[test]
fn new_rule_rejects_symlinked_rules_parent_without_writing_outside_repo() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".polint/rules")).unwrap();
    std::os::unix::fs::symlink(outside.path(), temp.path().join(".polint/rules/src")).unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "go", "escaped-rule"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("path escapes repository root"));

    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    assert!(!temp.path().join(".polint/rules/Cargo.toml").exists());
    assert!(!temp.path().join(".polint/tests").exists());
}

#[cfg(unix)]
#[test]
fn new_rule_rejects_symlinked_fixture_parent_before_mutating_rule_pack() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let rules = temp.path().join(".polint/rules");
    fs::create_dir_all(rules.join("src")).unwrap();
    fs::create_dir_all(temp.path().join(".polint/tests")).unwrap();
    std::os::unix::fs::symlink(outside.path(), temp.path().join(".polint/tests/rules")).unwrap();
    let cargo_sentinel = "# cargo sentinel\n";
    let main_sentinel = "fn main() { polint::runner::run_cli(vec![]) }\n";
    fs::write(rules.join("Cargo.toml"), cargo_sentinel).unwrap();
    fs::write(rules.join("src/main.rs"), main_sentinel).unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "escaped-fixture"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("path escapes repository root"));

    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    assert_eq!(
        fs::read_to_string(rules.join("Cargo.toml")).unwrap(),
        cargo_sentinel
    );
    assert_eq!(
        fs::read_to_string(rules.join("src/main.rs")).unwrap(),
        main_sentinel
    );
    assert!(!rules.join("src/escaped_fixture.rs").exists());
}

#[test]
fn new_rule_preflights_broken_fixture_parent_without_leaving_partial_pack() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".polint/tests")).unwrap();
    fs::write(temp.path().join(".polint/tests/rules"), "not a directory").unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "go", "transactional-rule"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not a directory"));

    assert!(!temp.path().join(".polint/rules").exists());
    assert_eq!(
        fs::read_to_string(temp.path().join(".polint/tests/rules")).unwrap(),
        "not a directory"
    );
}

#[test]
fn new_rule_rejects_fixture_destination_collision_without_mutating_pack() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = temp.path().join(".polint/tests/rules/demo");
    fs::create_dir_all(&fixture).unwrap();
    fs::write(fixture.join("sentinel"), "keep").unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "demo"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("rule fixture already exists"));

    assert!(!temp.path().join(".polint/rules").exists());
    assert_eq!(
        fs::read_to_string(fixture.join("sentinel")).unwrap(),
        "keep"
    );
}

#[test]
fn add_skill_installs_claude_skill_non_interactively() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "claude"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Installed Claude Code skill"));

    let skill = temp.path().join(".claude/skills/polint/SKILL.md");
    let contents = fs::read_to_string(skill).unwrap();
    assert!(contents.contains("name: polint"));
    assert!(contents.contains("polint check --format ai-friendly --fail-on none"));
    assert!(contents.contains("--jobs"));
    assert!(contents.contains(".polint/output/latest.json"));
    assert!(contents.contains("Do not `cat` the whole file"));
    assert!(contents.contains("polint ignores --shortstat"));
    assert!(contents.contains("docs/schemas/polint-report-v1.json"));
    assert!(contents.contains("polint ships no built-in"));
    assert!(contents.contains("use polint::sdk::prelude::*;"));
    assert!(contents.contains("FileMetrics<'_>"));
    assert!(contents.contains("ResolvedImports<'_>"));
    assert!(contents.contains("ModuleGraphFacts<'_>"));
    assert!(contents.contains("Symbols<'_>"));
    assert!(contents.contains("References<'_>"));
    assert!(contents.contains("symbols.by_name"));
    assert!(contents.contains("references.unresolved()"));
    assert!(contents.contains("Do not implement `Rule` manually"));
}

#[test]
fn add_skill_installs_codex_skill_to_agents_skills_by_default() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "codex"])
        .assert()
        .success()
        .stdout(predicate::str::contains(".agents/skills/polint/SKILL.md"));

    assert!(temp.path().join(".agents/skills/polint/SKILL.md").exists());
    assert!(!temp.path().join(".codex/skills/polint/SKILL.md").exists());
}

#[test]
fn add_skill_uses_existing_codex_skills_folder_when_present() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".codex/skills")).unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "codex"])
        .assert()
        .success()
        .stdout(predicate::str::contains(".codex/skills/polint/SKILL.md"));

    assert!(temp.path().join(".codex/skills/polint/SKILL.md").exists());
    assert!(!temp.path().join(".agents/skills/polint/SKILL.md").exists());
}

#[test]
fn add_skill_all_installs_claude_and_codex() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--all"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Installed Claude Code skill"))
        .stdout(predicate::str::contains("Installed Codex skill"));

    assert!(temp.path().join(".claude/skills/polint/SKILL.md").exists());
    assert!(temp.path().join(".agents/skills/polint/SKILL.md").exists());
}

#[test]
fn add_skill_prompts_when_agent_is_not_provided() {
    let temp = tempfile::tempdir().unwrap();
    let mut command = polint_cmd();
    command
        .current_dir(temp.path())
        .arg("add-skill")
        .write_stdin("1\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Install the polint skill"))
        .stdout(predicate::str::contains("Installed Claude Code skill"));

    assert!(temp.path().join(".claude/skills/polint/SKILL.md").exists());
    assert!(!temp.path().join(".agents/skills/polint/SKILL.md").exists());
}

#[test]
fn add_skill_prompts_before_overwriting_existing_skill() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "claude"])
        .assert()
        .success();

    let skill = temp.path().join(".claude/skills/polint/SKILL.md");
    fs::write(&skill, "sentinel").unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "claude"])
        .write_stdin("n\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Overwrite existing polint skill?"))
        .stdout(predicate::str::contains("Kept existing Claude Code skill"));
    assert_eq!(fs::read_to_string(&skill).unwrap(), "sentinel");

    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "claude"])
        .write_stdin("y\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Overwrite existing polint skill?"))
        .stdout(predicate::str::contains("Installed Claude Code skill"));
    assert!(fs::read_to_string(&skill).unwrap().contains("name: polint"));

    fs::write(&skill, "sentinel").unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "claude", "--force"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Overwrite existing polint skill?").not());
    assert!(fs::read_to_string(skill).unwrap().contains("name: polint"));
}

#[test]
fn add_skill_all_continues_when_existing_skill_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let claude_skill = temp.path().join(".claude/skills/polint/SKILL.md");
    write_file(&claude_skill, "sentinel");

    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--all"])
        .write_stdin("n\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Overwrite existing polint skill?"))
        .stdout(predicate::str::contains("Kept existing Claude Code skill"))
        .stdout(predicate::str::contains("Installed Codex skill"));

    assert_eq!(fs::read_to_string(claude_skill).unwrap(), "sentinel");
    assert!(temp.path().join(".agents/skills/polint/SKILL.md").exists());
}

#[cfg(unix)]
#[test]
fn add_skill_rejects_symlinked_agent_folder() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), temp.path().join(".claude")).unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["add-skill", "--agent", "claude"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "refusing to write through symlink",
        ));

    assert!(!outside.path().join("skills/polint/SKILL.md").exists());
}

#[test]
fn new_rule_go_creates_sdk_oriented_skeleton() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "go", "branch-error-paths"])
        .assert()
        .success();

    let rules = temp.path().join(".polint/rules");
    assert!(rules.join("Cargo.toml").exists());
    let manifest = fs::read_to_string(rules.join("Cargo.toml")).unwrap();
    let module = fs::read_to_string(rules.join("src/branch_error_paths.rs")).unwrap();
    let main = fs::read_to_string(rules.join("src/main.rs")).unwrap();
    assert!(manifest.contains("polint ="));
    assert!(main.contains("polint::runner::run_cli"));
    assert!(main.contains("branch_error_paths::branch_error_paths()"));
    assert!(module.contains("#[polint::rule("));
    assert!(module.contains("id = \"custom/branch-error-paths\""));
    assert!(module.contains("use polint::sdk::prelude::*;"));
    assert!(!module.contains("SourceFiles<'_>"));
    assert!(module.contains("tests: GoTests<'_>"));
    assert!(module.contains("branches: BranchObligations<'_>"));
    assert!(module.contains("tests.related_for_file(branch.file)"));
    assert!(module.contains("branches.iter()"));
    assert!(module.contains("Project-specific policy (heuristic)"));
    assert!(!module.contains("fn capabilities"));
    assert!(!module.contains("impl Rule"));
    let internal_core_path = ["crate", "core"].join("::");
    assert!(!module.contains(&internal_core_path));
}

#[test]
fn new_rule_go_generates_fixture_that_test_can_run() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "go", "branch-error-paths"])
        .assert()
        .success();
    point_generated_rule_pack_at_local_polint(temp.path());

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--no-cache", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(value["summary"]["total"], 2);
    assert_eq!(value["summary"]["failed"], 0, "{value:#?}");
}

#[test]
fn new_rule_ts_creates_sdk_oriented_skeleton() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "no-raw-brand-colors"])
        .assert()
        .success();

    let rules = temp.path().join(".polint/rules");
    let module = fs::read_to_string(rules.join("src/no_raw_brand_colors.rs")).unwrap();
    let main = fs::read_to_string(rules.join("src/main.rs")).unwrap();
    assert!(main.contains("polint::runner::run_cli"));
    assert!(main.contains("no_raw_brand_colors::no_raw_brand_colors()"));
    assert!(module.contains("#[polint::rule("));
    assert!(module.contains("id = \"custom/no-raw-brand-colors\""));
    assert!(module.contains("use polint::sdk::prelude::*;"));
    assert!(!module.contains("SourceFiles<'_>"));
    assert!(module.contains("literals: StringLiterals<'_>"));
    assert!(module.contains("jsx: JsxAttributes<'_>"));
    assert!(module.contains("for literal in literals.iter()"));
    assert!(module.contains("jsx.iter().count()"));
    assert!(!module.contains("fn capabilities"));
    assert!(!module.contains("impl Rule"));
    let internal_core_path = ["crate", "core"].join("::");
    assert!(!module.contains(&internal_core_path));
}

#[test]
fn new_rule_generic_uses_sdk_query_helpers() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "generic", "domain-names"])
        .assert()
        .success();

    let rules = temp.path().join(".polint/rules");
    let module = fs::read_to_string(rules.join("src/domain_names.rs")).unwrap();
    let main = fs::read_to_string(rules.join("src/main.rs")).unwrap();
    assert!(main.contains("polint::runner::run_cli"));
    assert!(main.contains("domain_names::domain_names()"));
    assert!(module.contains("#[polint::rule("));
    assert!(module.contains("id = \"custom/domain-names\""));
    assert!(module.contains("use polint::sdk::prelude::*;"));
    assert!(!module.contains("SourceFiles<'_>"));
    assert!(module.contains("functions: Functions<'_>"));
    assert!(module.contains("function.name == \"replaceMe\""));
    assert!(!module.contains("fn capabilities"));
    assert!(!module.contains("impl Rule"));
    let internal_core_path = ["crate", "core"].join("::");
    assert!(!module.contains(&internal_core_path));

    point_generated_rule_pack_at_local_polint(temp.path());
    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--no-cache", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(value["summary"]["total"], 2);
    assert_eq!(value["summary"]["failed"], 0, "{value:#?}");
}

#[test]
fn new_rule_rejects_unknown_language() {
    let temp = tempfile::tempdir().unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "python", "bad-python"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "unsupported rule language `python`",
        ));
}

#[test]
fn new_rule_js_uses_js_fixture_files_for_non_template_rules() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "js", "no-debug-name"])
        .assert()
        .success();

    assert!(
        temp.path()
            .join(".polint/tests/rules/no_debug_name/clean/src/example.js")
            .is_file()
    );
    assert!(
        !temp
            .path()
            .join(".polint/tests/rules/no_debug_name/clean/src/example.ts")
            .exists()
    );
}

#[test]
fn new_rule_policy_templates_reject_unbacked_language_combinations() {
    let temp = tempfile::tempdir().unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args([
            "new-rule",
            "go",
            "bad-flow",
            "--template",
            "request-to-shell",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "template `request-to-shell` is not available for Go yet",
        ));

    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "js", "bad-js", "--template", "secret-to-log"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "policy templates are currently available for `ts` and selected `go` templates",
        ));
}

#[test]
fn new_rule_policy_template_modules_use_public_sdk_only() {
    let cases = [
        (
            "ts",
            "request-to-shell",
            "DataFlow<'_>",
            "FlowQuery::new",
            "SourcePattern::http_request()",
            "SinkPattern::call(\"exec\")",
        ),
        (
            "ts",
            "secret-to-log",
            "DataFlow<'_>",
            "FlowQuery::new",
            "SourcePattern::secret_like",
            "SinkPattern::logger()",
        ),
        (
            "ts",
            "pii-to-analytics",
            "DataFlow<'_>",
            "FlowQuery::new",
            "email",
            "analyticsTrack",
        ),
        (
            "go",
            "sensitive-write-guard",
            "ControlFlow<'_>",
            "GuardQuery::new",
            "writeBalance",
            "validate_payment",
        ),
        (
            "go",
            "transaction-cleanup",
            "ControlFlow<'_>",
            "LifecycleQuery::new",
            "Begin",
            "Rollback",
        ),
        (
            "go",
            "raw-reachable-api",
            "Calls<'_>",
            "ReachQuery::new",
            "dangerousAdmin",
            "EventPattern::call(\"main\")",
        ),
        (
            "ts",
            "ssrf",
            "DataFlow<'_>",
            "FlowQuery::new",
            "SourcePattern::http_request()",
            "fetchUrl",
        ),
        (
            "ts",
            "dangerous-html",
            "DataFlow<'_>",
            "FlowQuery::new",
            "SourcePattern::http_request()",
            "setInnerHTML",
        ),
        (
            "ts",
            "unsafe-deserialization",
            "DataFlow<'_>",
            "FlowQuery::new",
            "SourcePattern::http_request()",
            "unsafeDeserialize",
        ),
        (
            "ts",
            "user-file-path",
            "DataFlow<'_>",
            "FlowQuery::new",
            "SourcePattern::http_request()",
            "readFile",
        ),
    ];

    for (language, template, view, query, first, second) in cases {
        let temp = tempfile::tempdir().unwrap();
        let rule_name = format!("template-{template}");
        polint_cmd()
            .current_dir(temp.path())
            .args(["new-rule", language, &rule_name, "--template", template])
            .assert()
            .success();

        let module_name = rule_name.replace('-', "_");
        let module = fs::read_to_string(
            temp.path()
                .join(".polint/rules/src")
                .join(format!("{module_name}.rs")),
        )
        .unwrap();
        assert!(module.contains("use polint::sdk::prelude::*;"), "{module}");
        assert!(module.contains("#[polint::rule("), "{module}");
        assert!(module.contains("severity = \"error\""), "{module}");
        assert!(module.contains(view), "{template}: {module}");
        assert!(module.contains(query), "{template}: {module}");
        assert!(module.contains(first), "{template}: {module}");
        assert!(module.contains(second), "{template}: {module}");
        if view == "DataFlow<'_>" {
            assert!(
                module.contains("query.max_depth = 24;"),
                "{template}: {module}"
            );
            assert!(
                module.contains("query.max_paths = 128;"),
                "{template}: {module}"
            );
        }
        if template == "raw-reachable-api" {
            assert!(module.contains("ctx.completeness().status_for(\"calls\")"));
            assert!(module.contains("analysis_completeness"));
        }
        assert!(module.contains("violation.diagnostic("), "{module}");
        assert!(!module.contains("Capabilities::new("), "{module}");
        assert!(!module.contains("impl Rule"), "{module}");
        assert!(!module.contains("polint::core"), "{module}");
        assert!(!module.contains("crate::core"), "{module}");
    }
}

#[test]
fn raw_reachable_template_labels_budget_incomplete_run() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args([
            "new-rule",
            "go",
            "budget-aware-reachability",
            "--template",
            "raw-reachable-api",
        ])
        .assert()
        .success();
    point_generated_rule_pack_at_local_polint(temp.path());
    write_file(
        &temp.path().join(".polint.toml"),
        r#"[workspace]
include = ["**/*.go"]
exclude = []

[rules]
paths = [".polint/rules"]

[languages.go]
module_roots = ["."]
package_patterns = ["./..."]

[solver.go]
max_candidates_per_callsite = 1
"#,
    );
    write_file(
        &temp.path().join("go.mod"),
        "module example.com/completeness\n\ngo 1.22\n",
    );
    let budget_fixture = fs::read_to_string(
        repo_root().join("tests/eval-fixtures/go-rta/iteration-cap/repo/main.go"),
    )
    .unwrap();
    write_file(&temp.path().join("main.go"), &budget_fixture);

    let report = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--no-cache",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    let diagnostic = diagnostics_for_rule(&report, "custom/budget-aware-reachability")
        .into_iter()
        .find(|diagnostic| {
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("Calls analysis is incomplete"))
        })
        .unwrap_or_else(|| panic!("missing template completeness diagnostic: {report:#?}"));
    assert!(diagnostic_has_evidence(
        diagnostic,
        "analysis_completeness",
        "budget_exceeded"
    ));
}

#[test]
fn new_rule_policy_templates_generate_fixture_tests() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    write_file(
        &temp.path().join("go.mod"),
        "module example.com/policytemplates\n\ngo 1.22\n",
    );

    for (language, template) in [
        ("ts", "request-to-shell"),
        ("ts", "secret-to-log"),
        ("ts", "pii-to-analytics"),
        ("go", "sensitive-write-guard"),
        ("go", "transaction-cleanup"),
        ("go", "raw-reachable-api"),
        ("ts", "ssrf"),
        ("ts", "dangerous-html"),
        ("ts", "unsafe-deserialization"),
        ("ts", "user-file-path"),
    ] {
        let rule_name = format!("template-{template}");
        polint_cmd()
            .current_dir(temp.path())
            .args(["new-rule", language, &rule_name, "--template", template])
            .assert()
            .success();
    }
    point_generated_rule_pack_at_local_polint(temp.path());

    let value = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--no-cache", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(value["summary"]["total"], 20);
    assert_eq!(value["summary"]["failed"], 0, "{value:#?}");
}

#[test]
fn new_rule_policy_templates_are_deterministic() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    write_file(
        &temp.path().join("go.mod"),
        "module example.com/policytemplatedeterminism\n\ngo 1.22\n",
    );

    for (language, template) in [
        ("ts", "secret-to-log"),
        ("go", "sensitive-write-guard"),
        ("go", "raw-reachable-api"),
    ] {
        let rule_name = format!("deterministic-{template}");
        polint_cmd()
            .current_dir(temp.path())
            .args(["new-rule", language, &rule_name, "--template", template])
            .assert()
            .success();
    }
    point_generated_rule_pack_at_local_polint(temp.path());

    let first = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--no-cache", "--format", "json"])
            .assert()
            .success(),
    );
    let second = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--no-cache", "--format", "json"])
            .assert()
            .success(),
    );

    assert_eq!(
        first["summary"], second["summary"],
        "{first:#?}\n{second:#?}"
    );
    assert_eq!(first["cases"], second["cases"], "{first:#?}\n{second:#?}");
    assert_eq!(first["summary"]["total"], 6);
    assert_eq!(first["summary"]["failed"], 0, "{first:#?}");
}

#[test]
fn rule_macro_rejects_unknown_fact_view_parameter() {
    let temp = tempfile::tempdir().unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    write_file(
        &temp.path().join("Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-macro-fail-smoke"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}" }}
"#,
        ),
    );
    write_file(
        &temp.path().join("src/main.rs"),
        r#"use polint::sdk::prelude::*;
use std::process::ExitCode;

struct UserDefinedFacts<'a>(&'a ());

#[polint::rule(
    id = "local/invalid-facts",
    description = "Invalid facts.",
    severity = "warn"
)]
fn invalid_facts(
    ctx: &mut RuleCtx<'_>,
    facts: UserDefinedFacts<'_>,
) -> RuleResult {
    let _ = (ctx, facts);
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![invalid_facts()])
}
"#,
    );

    cargo_cmd()
        .current_dir(temp.path())
        .args(["check", "--quiet"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "unsupported polint fact view parameter",
        ));
}

#[test]
fn rule_macro_rejects_shadowed_fact_view_names() {
    let temp = tempfile::tempdir().unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    write_file(
        &temp.path().join("Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-shadowed-facts-fail-smoke"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}" }}
"#,
        ),
    );
    write_file(
        &temp.path().join("src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::{RuleCtx, RuleResult};

struct Imports<'a>(&'a ());

#[polint::rule(
    id = "local/shadowed-imports",
    description = "Shadowed imports.",
    severity = "warn"
)]
fn shadowed_imports(ctx: &mut RuleCtx<'_>, _imports: Imports<'_>) -> RuleResult {
    let _ = ctx;
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![shadowed_imports()])
}
"#,
    );

    cargo_cmd()
        .current_dir(temp.path())
        .args(["check", "--quiet"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("mismatched types"));
}

#[test]
fn rule_macro_rejects_non_canonical_qualified_fact_view_paths() {
    let temp = tempfile::tempdir().unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    write_file(
        &temp.path().join("Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-qualified-facts-fail-smoke"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}" }}
"#,
        ),
    );
    write_file(
        &temp.path().join("src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::{RuleCtx, RuleResult};

mod local {
    pub struct Imports<'a>(&'a ());
}

#[polint::rule(
    id = "local/qualified-imports",
    description = "Qualified imports.",
    severity = "warn"
)]
fn qualified_imports(ctx: &mut RuleCtx<'_>, _imports: local::Imports<'_>) -> RuleResult {
    let _ = ctx;
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![qualified_imports()])
}
"#,
    );

    cargo_cmd()
        .current_dir(temp.path())
        .args(["check", "--quiet"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "fact-view parameters must use canonical polint SDK fact views",
        ));
}

#[test]
fn rule_macro_rejects_non_analyzable_rule_signatures() {
    let temp = tempfile::tempdir().unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    write_file(
        &temp.path().join("Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-signature-fail-smoke"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}" }}
"#,
        ),
    );
    write_file(
        &temp.path().join("src/main.rs"),
        r#"use polint::sdk::prelude::*;
use std::process::ExitCode;

#[polint::rule(
    id = "local/async-rule",
    description = "Async rule.",
    severity = "warn"
)]
async fn async_rule(ctx: &mut RuleCtx<'_>) -> RuleResult {
    let _ = ctx;
    Ok(())
}

#[polint::rule(
    id = "local/value-return",
    description = "Value return.",
    severity = "warn"
)]
fn value_return(ctx: &mut RuleCtx<'_>) -> RuleResult<usize> {
    let _ = ctx;
    Ok(1)
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![async_rule(), value_return()])
}
"#,
    );

    cargo_cmd()
        .current_dir(temp.path())
        .args(["check", "--quiet"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("plain non-generic sync functions")
                .and(predicate::str::contains("RuleResult<()>")),
        );
}

#[test]
fn external_rule_cannot_manually_implement_rule_trait() {
    let temp = tempfile::tempdir().unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    write_file(
        &temp.path().join("Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-manual-rule-fail-smoke"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}" }}
"#,
        ),
    );
    write_file(
        &temp.path().join("src/main.rs"),
        r#"use polint::sdk::prelude::*;

struct ManualRule;

impl Rule for ManualRule {}

fn main() {}
"#,
    );

    cargo_cmd()
        .current_dir(temp.path())
        .args(["check", "--quiet"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "expected trait, found struct `Rule`",
        ));
}

#[test]
fn external_prelude_does_not_export_manual_capability_types() {
    let temp = tempfile::tempdir().unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    write_file(
        &temp.path().join("Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-capabilities-prelude-fail-smoke"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}" }}
"#,
        ),
    );
    write_file(
        &temp.path().join("src/main.rs"),
        r#"use polint::sdk::prelude::*;

fn main() {
    let _ = Capabilities::new();
}
"#,
    );

    cargo_cmd()
        .current_dir(temp.path())
        .args(["check", "--quiet"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "use of undeclared type `Capabilities`",
        ));
}

#[test]
fn external_generated_rule_uses_sdk_facts_settings_and_reports_diagnostic() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "no-todo-literals"])
        .assert()
        .success();

    point_generated_rule_pack_at_local_polint(temp.path());
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]

[profiles.sdk]
rules = ["custom/no-todo-literals"]

[[rules.config]]
id = "custom/no-todo-literals"
severity = "warn"
files = ["src/**/*.ts"]
token = "TODO"
message = "Configured forbidden literal found."
"#,
    );
    write_file(
        &temp.path().join(".polint/rules/src/no_todo_literals.rs"),
        r#"use polint::sdk::prelude::*;

#[polint::rule(
    id = "custom/no-todo-literals",
    description = "Reject configured placeholder literals.",
    severity = "warn"
)]
pub(crate) fn no_todo_literals(
    ctx: &mut RuleCtx<'_>,
    literals: StringLiterals<'_>,
) -> RuleResult {
    let token = ctx
        .options()
        .settings
        .get("token")
        .and_then(|value| value.as_str())
        .unwrap_or("TODO")
        .to_string();
    let message = ctx
        .options()
        .settings
        .get("message")
        .and_then(|value| value.as_str())
        .unwrap_or("Forbidden literal found.")
        .to_string();
    let rule_id = ctx.rule_id().to_string();
    let mut diagnostics = Vec::new();

    for literal in literals.iter() {
        let file = ctx.file_path(literal.file);
        if file_in_scope(ctx.options(), &file) && literal.value == token {
            diagnostics.push(
                Diagnostic::warning(
                    rule_id.clone(),
                    file,
                    literal.span.diagnostic_range(),
                    message.clone(),
                )
                .with_evidence("token", token.clone()),
            );
        }
    }

    for diagnostic in diagnostics {
        ctx.report(diagnostic);
    }
    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/component.ts"),
        r#"export const status = "TODO";"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "sdk",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let diagnostics = diagnostics_for_rule(&json, "custom/no-todo-literals");
    assert_eq!(diagnostics.len(), 1, "{json:#?}");
    assert_eq!(diagnostics[0]["file"], "src/component.ts");
    assert_eq!(
        diagnostics[0]["message"],
        "Configured forbidden literal found."
    );
    assert!(diagnostic_has_evidence(diagnostics[0], "token", "TODO"));
}

#[test]
fn external_rule_json_preserves_indexed_unicode_crlf_and_eof_span() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_phase41_rule_pack(
        temp.path(),
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode { runner::run_cli(vec![rule::rule()]) }
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/indexed-span", description = "Indexed span", severity = "warn")]
pub(crate) fn rule(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    for literal in literals.iter().filter(|literal| literal.value == "πneedle") {
        ctx.warn(&literal.span, "indexed span matched");
    }
    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/component.ts"),
        "const prior = \"é\";\r\nconst target = \"πneedle\"",
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let diagnostics = diagnostics_for_rule(&json, "local/indexed-span");
    let range = &diagnostics
        .first()
        .unwrap_or_else(|| panic!("missing indexed-span diagnostic: {json:#?}"))["range"];

    assert_eq!(
        (
            diagnostics.len(),
            range["start_line"].as_u64(),
            range["start_col"].as_u64(),
            range["end_line"].as_u64(),
            range["end_col"].as_u64(),
        ),
        (1, Some(2), Some(16), Some(2), Some(25))
    );
}

#[test]
fn check_ai_friendly_saves_full_json_and_prints_compact_summary() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "ts", "no-todo-literals"])
        .assert()
        .success();

    point_generated_rule_pack_at_local_polint(temp.path());
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]

[[rules.config]]
id = "custom/no-todo-literals"
severity = "warn"
files = ["src/**/*.ts"]
"#,
    );
    write_file(
        &temp.path().join(".polint/rules/src/no_todo_literals.rs"),
        r#"use polint::sdk::prelude::*;

#[polint::rule(
    id = "custom/no-todo-literals",
    description = "Reject TODO literals.",
    severity = "warn"
)]
pub(crate) fn no_todo_literals(
    ctx: &mut RuleCtx<'_>,
    literals: StringLiterals<'_>,
) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    let mut diagnostics = Vec::new();
    for literal in literals.iter() {
        if literal.value == "TODO" {
            diagnostics.push(Diagnostic::warning(
                rule_id.clone(),
                ctx.file_path(literal.file),
                literal.span.diagnostic_range(),
                "Configured forbidden literal found.",
            ));
        }
    }
    for diagnostic in diagnostics {
        ctx.report(diagnostic);
    }
    Ok(())
}
"#,
    );
    write_file(
        &temp.path().join("src/component.ts"),
        r#"export const status = "TODO";"#,
    );

    let stdout = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "ai-friendly", "--fail-on", "none"])
            .assert()
            .success(),
    );

    assert!(
        stdout.contains("polint: 1 diagnostic across 1 rule"),
        "{stdout}"
    );
    assert!(stdout.contains("custom/no-todo-literals: 1"), "{stdout}");
    assert!(
        stdout.contains("warn[custom/no-todo-literals]: Configured forbidden literal found."),
        "{stdout}"
    );
    assert!(stdout.contains("--> src/component.ts:"), "{stdout}");
    assert!(stdout.contains("fingerprint:"), "{stdout}");
    assert!(
        stdout.contains("Full JSON: .polint/output/latest.json"),
        "{stdout}"
    );
    assert!(
        stdout.contains("jq '.summary.by_rule' .polint/output/latest.json"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "jq '.summary.rules[] | select(.diagnostics_emitted == 0)' .polint/output/latest.json"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "jq '[.diagnostics[] | select(.rule_id==\"custom/no-todo-literals\")][0:20]' .polint/output/latest.json"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "jq '.diagnostics[] | select(.file==\"src/component.ts\") | {rule_id, range, message}' .polint/output/latest.json | head -c 12000"
        ),
        "{stdout}"
    );
    assert!(
        !stdout.contains("\"diagnostics\""),
        "stdout should stay compact: {stdout}"
    );

    let latest = temp.path().join(".polint/output/latest.json");
    let report: serde_json::Value = serde_json::from_str(&fs::read_to_string(&latest).unwrap())
        .unwrap_or_else(|error| panic!("AI-friendly report should be JSON: {error}"));
    assert_eq!(
        report["schema"],
        "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-ai-friendly-v1.json"
    );
    assert_eq!(report["summary"]["total_diagnostics"], 1);
    assert_eq!(report["summary"]["rules_triggered"], 1);
    assert_eq!(
        report["summary"]["by_rule"][0]["rule_id"],
        "custom/no-todo-literals"
    );
    let rules = report["summary"]["rules"]
        .as_array()
        .expect("summary.rules must be present");
    let silent_or_hit = rules
        .iter()
        .find(|row| row["rule_id"] == "custom/no-todo-literals");
    let row = silent_or_hit.expect("registered rule must appear in summary.rules");
    assert_eq!(row["planned"], true);
    assert_eq!(row["capabilities_ok"], true);
    assert!(row["files_in_scope"].as_u64().unwrap() > 0);
    assert_eq!(row["diagnostics_emitted"], 1);
    assert_eq!(report["examples"].as_array().unwrap().len(), 1);
    assert_eq!(report["examples"][0]["rule_id"], "custom/no-todo-literals");
    assert_eq!(report["examples"][0]["labels"], serde_json::json!([]));
    assert_eq!(report["examples"][0]["help"], serde_json::Value::Null);
    assert_eq!(report["examples"][0]["evidence"], serde_json::json!([]));
    assert_eq!(report["examples"][0]["suggestions"], serde_json::json!([]));
    assert_eq!(report["examples"][0]["fix"], serde_json::Value::Null);
    assert_eq!(diagnostics(&report).len(), 1);
    assert_eq!(diagnostics(&report)[0]["file"], "src/component.ts");

    let nested_gitignore = fs::read_to_string(temp.path().join(".polint/.gitignore")).unwrap();
    assert!(nested_gitignore.contains("output/"), "{nested_gitignore}");
    let output_entries = fs::read_dir(temp.path().join(".polint/output"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<BTreeSet<_>>();
    assert!(output_entries.contains("latest.json"), "{output_entries:?}");
    assert!(
        output_entries
            .iter()
            .any(|name| name.starts_with("check-") && name.ends_with(".json")),
        "{output_entries:?}"
    );
}

#[test]
fn external_rule_consumes_derived_metric_signals_through_public_sdk() {
    let temp = tempfile::tempdir().unwrap();
    write_metric_signal_rule_repo(temp.path());

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let diagnostics = diagnostics_for_rule(&json, "local/code-quality-signals");
    assert!(
        diagnostics.len() >= 6,
        "expected file, function, and complexity diagnostics for Go and TS: {json:#?}"
    );
    for file in ["src/router.go", "src/panel.ts"] {
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic["file"] == file),
            "expected metric signal diagnostics in {file}: {json:#?}"
        );
    }
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic_has_evidence(diagnostic, "file_lines", "")),
        "expected file metric evidence: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| diagnostic_has_evidence(
            diagnostic,
            "function_lines",
            ""
        )),
        "expected function metric evidence: {json:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic_has_evidence(diagnostic, "complexity", "")),
        "expected complexity metric evidence: {json:#?}"
    );
}

#[test]
fn check_suppresses_next_line_ignore_and_ignores_reports_stats() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/component.ts"),
        r#"// polint-ignore-next-line local/no-todo-literals -- legacy fixture
export const skipped = "TODO";
export const reported = "TODO";
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let diagnostics = diagnostics_for_rule(&json, "local/no-todo-literals");
    assert_eq!(diagnostics.len(), 1, "{json:#?}");
    assert_eq!(diagnostics[0]["range"]["start_line"], 3);

    let report = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["ignores", "--format", "json", "--filter", "local/*"])
            .assert()
            .success(),
    );
    assert_eq!(report["summary"]["directives"], 1, "{report:#?}");
    assert_eq!(report["summary"]["active"], 1);
    assert_eq!(report["summary"]["suppressed_diagnostics"], 1);
    assert_eq!(
        report["directives"][0]["suppressed"][0]["rule_id"],
        "local/no-todo-literals"
    );

    let shortstat = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["ignores", "--shortstat"])
            .assert()
            .success(),
    );
    assert!(shortstat.contains("1 directives, 1 active"), "{shortstat}");
}

#[test]
fn check_reports_missing_reason_when_config_requires_it_but_still_suppresses() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), true);
    write_file(
        &temp.path().join("src/component.ts"),
        r#"// polint-ignore-next-line local/no-todo-literals
export const skipped = "TODO";
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        diagnostics_for_rule(&json, "local/no-todo-literals").is_empty(),
        "{json:#?}"
    );
    let missing = diagnostics_for_rule(&json, "polint/ignore-missing-reason");
    assert_eq!(missing.len(), 1, "{json:#?}");
    assert_eq!(missing[0]["file"], "src/component.ts");

    let report = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["ignores", "--format", "json"])
            .assert()
            .success(),
    );
    assert_eq!(report["summary"]["missing_reasons"], 1);
    assert_eq!(report["summary"]["suppressed_diagnostics"], 1);
    assert_eq!(report["directives"][0]["status"], "missing_reason");
}

#[test]
fn check_reports_unused_and_malformed_ignore_directives() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/component.ts"),
        r#"// polint-ignore-next-line local/no-todo-literals -- no finding here
export const ok = "DONE";
// polint-ignore-next-line
export const also_ok = "DONE";
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostics_for_rule(&json, "polint/unused-ignore").len(),
        1,
        "{json:#?}"
    );
    assert_eq!(
        diagnostics_for_rule(&json, "polint/malformed-ignore").len(),
        1,
        "{json:#?}"
    );
}

#[test]
fn baseline_create_writes_compact_yaml_entries() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/component.ts"),
        r#"export const marker = "TODO";
"#,
    );

    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create"])
        .assert()
        .success();

    let baseline = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(
        baseline.starts_with("version: 1\n\nbaseline:\n"),
        "{baseline}"
    );
    assert!(
        baseline.contains("  - 'local/no-todo-literals "),
        "{baseline}"
    );
    assert!(baseline.contains(" src/component.ts'\n"), "{baseline}");
    assert!(baseline.ends_with("ignore: []\n"), "{baseline}");
}

#[test]
fn baseline_create_preserves_repeated_default_diagnostics_in_same_file() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/component.ts"),
        r#"export const first = "TODO";
export const second = "TODO";
"#,
    );

    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create"])
        .assert()
        .success();

    let baseline = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert_eq!(baseline.matches("local/no-todo-literals").count(), 2);

    let existing_json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--baseline",
                "--new-only",
                "--format",
                "json",
                "--fail-on",
                "warn",
            ])
            .assert()
            .success(),
    );
    assert_eq!(diagnostics(&existing_json).len(), 0, "{existing_json:#?}");
}

#[test]
fn check_baseline_new_only_passes_existing_and_fails_new_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/existing.ts"),
        r#"export const existing = "TODO";
"#,
    );

    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create"])
        .assert()
        .success();

    let existing_json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--baseline",
                "--new-only",
                "--format",
                "json",
                "--fail-on",
                "warn",
            ])
            .assert()
            .success(),
    );
    assert_eq!(diagnostics(&existing_json).len(), 0, "{existing_json:#?}");

    write_file(
        &temp.path().join("src/new.ts"),
        r#"export const new_marker = "TODO";
"#,
    );
    let new_json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--baseline",
                "--new-only",
                "--format",
                "json",
                "--fail-on",
                "warn",
            ])
            .assert()
            .failure(),
    );
    let diagnostics = diagnostics_for_rule(&new_json, "local/no-todo-literals");
    assert_eq!(diagnostics.len(), 1, "{new_json:#?}");
    assert_eq!(diagnostics[0]["file"], "src/new.ts");
}

#[test]
fn check_baseline_central_ignore_suppresses_matching_diagnostic() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/component.ts"),
        r#"export const marker = "TODO";
"#,
    );
    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let diagnostic = diagnostics_for_rule(&json, "local/no-todo-literals")[0];
    let fingerprint = diagnostic["stable_fingerprint"].as_str().unwrap();
    write_file(
        &temp.path().join(".polint/baseline.yaml"),
        &format!(
            r#"version: 1

baseline: []
ignore:
  - "local/no-todo-literals {fingerprint} src/component.ts"
"#
        ),
    );

    let ignored_json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--baseline",
                "--format",
                "json",
                "--fail-on",
                "warn",
            ])
            .assert()
            .success(),
    );

    assert_eq!(diagnostics(&ignored_json).len(), 0, "{ignored_json:#?}");
}

#[test]
fn baseline_update_removes_fixed_entries() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/keep.ts"),
        r#"export const keep = "TODO";
"#,
    );
    write_file(
        &temp.path().join("src/fix.ts"),
        r#"export const fix = "TODO";
"#,
    );
    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create"])
        .assert()
        .success();

    write_file(
        &temp.path().join("src/fix.ts"),
        r#"export const fix = "DONE";
"#,
    );
    let stdout = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["baseline", "update"])
            .assert()
            .success(),
    );

    let baseline = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(baseline.contains("src/keep.ts"), "{baseline}");
    assert!(!baseline.contains("src/fix.ts"), "{baseline}");
    assert!(stdout.contains("fixed: 1"), "{stdout}");
}

#[test]
fn baseline_update_refreshes_unambiguous_moved_default_diagnostic_paths() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/old.ts"),
        r#"export const old_marker = "TODO";
"#,
    );
    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create"])
        .assert()
        .success();

    fs::remove_file(temp.path().join("src/old.ts")).unwrap();
    write_file(
        &temp.path().join("src/new.ts"),
        r#"export const new_marker = "TODO";
"#,
    );
    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--baseline", "--new-only", "--fail-on", "warn"])
        .assert()
        .success();

    let stdout = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["baseline", "update"])
            .assert()
            .success(),
    );

    let baseline = fs::read_to_string(temp.path().join(".polint/baseline.yaml")).unwrap();
    assert!(baseline.contains("src/new.ts"), "{baseline}");
    assert!(!baseline.contains("src/old.ts"), "{baseline}");
    assert!(stdout.contains("existing: 1"), "{stdout}");
    assert!(stdout.contains("stale_path: 1"), "{stdout}");
}

#[test]
fn check_baseline_rejects_malformed_yaml_entry() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);
    write_file(
        &temp.path().join("src/component.ts"),
        r#"export const marker = "TODO";
"#,
    );
    write_file(
        &temp.path().join(".polint/baseline.yaml"),
        r#"version: 1
baseline:
  - "local/no-todo-literals"
"#,
    );

    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--baseline"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid baseline entry"));
}

#[test]
fn baseline_commands_reject_custom_baseline_paths() {
    let temp = tempfile::tempdir().unwrap();
    write_no_todo_rule_repo(temp.path(), false);

    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "create", "--output", ".polint-baseline.yaml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected argument"));

    polint_cmd()
        .current_dir(temp.path())
        .args(["baseline", "update", "--baseline", ".polint-baseline.yaml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected argument"));

    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--baseline=.polint-baseline.yaml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected value"));
}

#[test]
fn check_new_only_requires_baseline() {
    let temp = tempfile::tempdir().unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--new-only"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--new-only requires --baseline"));
}

#[test]
fn check_with_no_bundled_rules_reports_no_policy_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    fs::write(
        temp.path().join("component.tsx"),
        "export function Button() { return <button style={{ color: \"#ff00aa\" }}>Pay</button>; }",
    )
    .unwrap();

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(diagnostics(&json).len(), 0);
}

#[test]
fn check_reports_go_parser_diagnostic_for_invalid_source() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase4]
rules = []
"#,
    );
    write_file(
        &temp.path().join("broken.go"),
        "package broken\nfunc Broken( {\n",
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase4",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let diagnostic = diagnostics(&json)
        .iter()
        .find(|diagnostic| {
            diagnostic["rule_id"] == "parser/go" && diagnostic["file"] == "broken.go"
        })
        .expect("invalid Go source should emit parser/go for broken.go");
    assert!(
        diagnostic["message"]
            .as_str()
            .is_some_and(|message| message.contains("syntax error")),
        "parser/go diagnostic should mention syntax error: {diagnostic:#?}"
    );
}

#[test]
fn check_clean_go_fixture_has_no_parser_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase4]
rules = []
"#,
    );
    write_file(
        &temp.path().join("payment.go"),
        include_str!("../../../tests/fixtures/go/clean/payment.go"),
    );
    write_file(
        &temp.path().join("payment_test.go"),
        include_str!("../../../tests/fixtures/go/clean/payment_test.go"),
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase4",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert!(
        !diagnostics(&json)
            .iter()
            .any(|diagnostic| diagnostic["rule_id"] == "parser/go"),
        "clean Go fixtures should not emit parser/go diagnostics: {json:#?}"
    );
}

#[test]
fn check_go_1_26_new_expr_repro_forms_have_no_parser_diagnostic() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase4]
rules = []
"#,
    );
    for (name, source) in [
        (
            "new_int.go",
            "package models\n\nfunc Example() { _ = new(int) }\n",
        ),
        (
            "new_literal.go",
            "package models\n\nfunc Example() { _ = new(1) }\n",
        ),
        (
            "new_qualified_type.go",
            "package models\n\nfunc Example() { _ = new(types.Cost) }\n",
        ),
        (
            "new_call.go",
            "package models\n\nfunc Example() { _ = new(types.NewCost(0.35)) }\n",
        ),
    ] {
        write_file(&temp.path().join(name), source);
    }

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase4",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert!(
        !diagnostics(&json)
            .iter()
            .any(|diagnostic| diagnostic["rule_id"] == "parser/go"),
        "Go 1.26 new(expr) repro forms should not emit parser/go: {json:#?}"
    );
}

#[test]
fn check_go_1_26_new_expr_in_struct_literal_field_has_no_parser_diagnostic() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase4]
rules = []
"#,
    );
    write_file(
        &temp.path().join("pricing.go"),
        r#"package models

import "example.com/app/money"

type Pricing struct {
	PerUnit *money.Amount
}

func Example() Pricing {
	return Pricing{
		PerUnit: new(money.NewAmount(2.50)),
	}
}
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase4",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert!(
        !diagnostics(&json)
            .iter()
            .any(|diagnostic| diagnostic["rule_id"] == "parser/go"),
        "Go 1.26 new(expr) in a struct-literal field should not emit parser/go: {json:#?}"
    );
}

#[test]
fn check_go_named_profile_uses_branch_and_test_facts() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase4]
rules = ["local/go-branch-obligations"]
"#,
    );
    write_file(
        &temp.path().join("payment.go"),
        include_str!("../../../tests/fixtures/go/failing/payment.go"),
    );

    let json = stdout_json(
        go_branch_obligations_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase4",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let diagnostic = diagnostics(&json)
        .iter()
        .find(|diagnostic| diagnostic["rule_id"] == "local/go-branch-obligations")
        .expect("failing Go fixture should emit branch-obligation diagnostic");
    assert!(
        diagnostic_has_evidence(diagnostic, "edge", ""),
        "branch diagnostic should include edge evidence: {diagnostic:#?}"
    );
    assert!(
        diagnostic["help"]
            .as_str()
            .is_some_and(|help| help.contains("heuristic")),
        "branch diagnostic help should disclose heuristic behavior: {diagnostic:#?}"
    );
}

#[test]
fn check_go_import_boundary_uses_import_facts() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase4]
rules = ["local/go-import-boundaries"]

[[rules.config]]
id = "local/go-import-boundaries"
files = ["**/*.go"]

[rules.config.forbidden_imports]
"**/*.go" = ["net/http"]
"#,
    );
    write_file(
        &temp.path().join("main.go"),
        "package main\nimport \"net/http\"\nfunc main() { _ = http.MethodGet }\n",
    );

    let json = stdout_json(
        go_import_boundaries_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase4",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let diagnostic = diagnostics(&json)
        .iter()
        .find(|diagnostic| diagnostic["rule_id"] == "local/go-import-boundaries")
        .expect("forbidden Go import should emit import-boundary diagnostic");
    assert!(
        diagnostic_has_evidence(diagnostic, "import", "net/http"),
        "import-boundary diagnostic should include net/http evidence: {diagnostic:#?}"
    );
}

#[test]
fn check_reports_ts_parser_diagnostic_for_invalid_source() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase5]
rules = []
"#,
    );
    write_file(&temp.path().join("broken.ts"), "export function Broken( {");

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase5",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let diagnostic = diagnostics(&json)
        .iter()
        .find(|diagnostic| {
            diagnostic["rule_id"] == "parser/ts" && diagnostic["file"] == "broken.ts"
        })
        .expect("invalid TS source should emit parser/ts for broken.ts");
    assert!(
        diagnostic["message"]
            .as_str()
            .is_some_and(|message| { message.contains("TS/JS parser reported a syntax error") }),
        "parser/ts diagnostic should mention syntax error: {diagnostic:#?}"
    );
}

#[test]
fn check_clean_ts_fixture_has_no_parser_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase5]
rules = []
"#,
    );
    write_file(
        &temp.path().join("component.tsx"),
        include_str!("../../../tests/fixtures/ts/clean/component.tsx"),
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase5",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert!(
        !diagnostics(&json)
            .iter()
            .any(|diagnostic| diagnostic["rule_id"] == "parser/ts"),
        "clean TS fixture should not emit parser/ts diagnostics: {json:#?}"
    );
}

#[test]
fn check_ts_named_profile_uses_phase5_facts() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r##"
[profiles.phase5]
rules = ["local/ts-cyclomatic-complexity"]

[[rules.config]]
id = "local/ts-cyclomatic-complexity"
max = 3
files = ["**/*.tsx", "**/*.ts", "**/*.jsx", "**/*.js"]
"##,
    );
    write_file(
        &temp.path().join("component.tsx"),
        include_str!("../../../tests/fixtures/ts/failing/component.tsx"),
    );

    let json = stdout_json(
        ts_complexity_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase5",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let complexity = diagnostics(&json)
        .iter()
        .find(|diagnostic| diagnostic["rule_id"] == "local/ts-cyclomatic-complexity")
        .expect("failing TS fixture should emit TS complexity diagnostic");
    assert!(
        diagnostic_has_evidence(complexity, "complexity", ""),
        "complexity diagnostic should include complexity evidence: {complexity:#?}"
    );
}

#[test]
fn check_ts_design_token_example_reports_raw_colors() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[profiles.phase5]
rules = ["local/no-raw-colors"]

[[rules.config]]
id = "local/no-raw-colors"
files = ["**/*.tsx", "**/*.ts", "**/*.jsx", "**/*.js"]
"#,
    );
    write_file(
        &temp.path().join("Button.tsx"),
        include_str!("../../../examples/ts-design-tokens/Button.tsx"),
    );

    let json = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase5",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let diagnostic = diagnostics(&json)
        .iter()
        .find(|diagnostic| diagnostic["rule_id"] == "local/no-raw-colors")
        .expect("TS design-token example should emit raw-color diagnostic");
    assert_eq!(diagnostic["file"], "Button.tsx");
}

#[test]
fn check_mixed_fixture_handles_go_and_ts_sources() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join("mixed/main.go"),
        include_str!("../../../tests/fixtures/mixed/main.go"),
    );
    write_file(
        &temp.path().join("mixed/view.ts"),
        include_str!("../../../tests/fixtures/mixed/view.ts"),
    );
    write_file(
        &temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["mixed/**"]
exclude = []

[profiles.mixed]
rules = []
"#,
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "mixed",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert!(
        json.get("version").and_then(|v| v.as_u64()) == Some(2) && diagnostics(&json).is_empty(),
        "check output should be polint JSON report: {json:#?}"
    );
}

#[test]
fn checked_in_examples_are_runnable_cli_fixtures() {
    struct ExampleCase {
        name: &'static str,
        rule_modules: &'static [&'static str],
        expected_rules: &'static [&'static str],
        expected_files: &'static [&'static str],
    }

    let cases: &[ExampleCase] = &[
        ExampleCase {
            name: "basic",
            rule_modules: &["no_raw_colors.rs"],
            expected_rules: &["local/no-raw-colors"],
            expected_files: &["Button.tsx"],
        },
        ExampleCase {
            name: "code-quality-metrics",
            rule_modules: &[
                "large_files.rs",
                "large_functions.rs",
                "code_quality_score.rs",
            ],
            expected_rules: &[
                "local/large-file",
                "local/large-function",
                "local/code-quality-score",
            ],
            expected_files: &["service.go", "Panel.tsx"],
        },
        ExampleCase {
            name: "comment-ignores",
            rule_modules: &["no_denied_literals.rs"],
            expected_rules: &["local/no-denied-literals"],
            expected_files: &["app.ts"],
        },
        ExampleCase {
            name: "config-denied-literal",
            rule_modules: &["no_denied_literals.rs"],
            expected_rules: &["local/no-denied-literals"],
            expected_files: &["query.ts"],
        },
        ExampleCase {
            name: "custom-rule-go",
            rule_modules: &["require_error_branch_tests.rs"],
            expected_rules: &["local/require-error-branch-tests"],
            expected_files: &["authorize.go"],
        },
        ExampleCase {
            name: "custom-rule-ts",
            rule_modules: &["no_product_hex_colors.rs"],
            expected_rules: &["local/no-product-hex-colors"],
            expected_files: &["Button.tsx"],
        },
        ExampleCase {
            name: "go-branch-obligations",
            rule_modules: &["go_branch_obligations.rs"],
            expected_rules: &["local/go-branch-obligations"],
            expected_files: &["authorize.go"],
        },
        ExampleCase {
            name: "go-complexity",
            rule_modules: &["go_complexity.rs"],
            expected_rules: &["local/go-cyclomatic-complexity"],
            expected_files: &["router.go"],
        },
        ExampleCase {
            name: "go-import-boundaries",
            rule_modules: &["go_import_boundaries.rs"],
            expected_rules: &["local/go-import-boundaries"],
            expected_files: &["handler.go"],
        },
        ExampleCase {
            name: "go-sensitive-writes",
            rule_modules: &["no_sensitive_balance_writes.rs"],
            expected_rules: &["local/no-sensitive-balance-writes"],
            expected_files: &["ledger.go"],
        },
        ExampleCase {
            name: "go-test-quality",
            rule_modules: &["go_test_quality.rs"],
            expected_rules: &["local/go-test-quality"],
            expected_files: &["payment_test.go"],
        },
        ExampleCase {
            name: "ts-complexity",
            rule_modules: &["ts_complexity.rs"],
            expected_rules: &["local/ts-cyclomatic-complexity"],
            expected_files: &["label.ts"],
        },
        ExampleCase {
            name: "ts-design-tokens",
            rule_modules: &["no_raw_colors.rs"],
            expected_rules: &["local/no-raw-colors"],
            expected_files: &["Button.tsx"],
        },
        ExampleCase {
            name: "ts-no-raw-api-calls",
            rule_modules: &["no_raw_api_calls.rs"],
            expected_rules: &["local/no-raw-api-calls"],
            expected_files: &["src/user-page.ts"],
        },
    ];

    for case in cases {
        let example = case.name;
        let example_dir = repo_root().join("examples").join(example);
        assert!(
            example_dir.join("README.md").exists(),
            "{example} should document how to run the example"
        );
        assert!(
            example_dir.join(".polint.toml").exists(),
            "{example} should be runnable as a mini repository"
        );
        assert!(
            case.rule_modules.iter().all(|rule_module| example_dir
                .join(".polint/rules/src")
                .join(rule_module)
                .exists()),
            "{example} should contain its local rule implementations ({:?})",
            case.rule_modules
        );

        let json = stdout_json(
            polint_cmd()
                .current_dir(&example_dir)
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

        let actual_rules = diagnostics(&json)
            .iter()
            .filter_map(|diagnostic| diagnostic["rule_id"].as_str())
            .collect::<std::collections::BTreeSet<_>>();
        let expected_rules = case
            .expected_rules
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            actual_rules, expected_rules,
            "{example} should emit only its expected local rules: {json:#?}"
        );
        for file in case.expected_files {
            assert!(
                diagnostics(&json)
                    .iter()
                    .any(|diagnostic| diagnostic["file"] == *file),
                "{example} should report a diagnostic in {file}: {json:#?}"
            );
        }
    }
}

#[test]
fn ts_no_raw_api_calls_example_reports_resolved_and_unresolved_calls() {
    let example_dir = repo_root().join("examples/ts-no-raw-api-calls");
    let json = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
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

    let diagnostics = diagnostics_for_rule(&json, "local/no-raw-api-calls");
    assert_eq!(diagnostics.len(), 2, "{json:#?}");
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["file"] == "src/user-page.ts"
                && diagnostic_has_evidence(diagnostic, "api", "rawRequest")
                && diagnostic_has_evidence(diagnostic, "status", "Resolved")
                && diagnostic_has_evidence(diagnostic, "precision", "ExactLocal")
        }),
        "expected resolved rawRequest call diagnostic: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["file"] == "src/user-page.ts"
                && diagnostic_has_evidence(diagnostic, "api", "fetch")
                && diagnostic_has_evidence(diagnostic, "status", "Unresolved")
                && diagnostic_has_evidence(diagnostic, "symbol_id", "unresolved")
        }),
        "expected unresolved fetch call diagnostic: {json:#?}"
    );
}

#[test]
fn go_sensitive_writes_example_reports_write_and_readwrite_references() {
    let example_dir = repo_root().join("examples/go-sensitive-writes");
    let json = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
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

    let diagnostics = diagnostics_for_rule(&json, "local/no-sensitive-balance-writes");
    assert_eq!(diagnostics.len(), 2, "{json:#?}");
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic["file"] == "ledger.go"
                && diagnostic_has_evidence(diagnostic, "field", "Balance")
                && diagnostic_has_evidence(diagnostic, "status", "Resolved")
                && diagnostic_has_evidence(diagnostic, "precision", "ExactSemantic")
        }),
        "expected only exact semantic Balance write diagnostics in ledger.go: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| diagnostic_has_evidence(
            diagnostic,
            "reference_kind",
            "Write"
        )),
        "expected a direct write diagnostic: {json:#?}"
    );
    assert!(
        diagnostics.iter().any(|diagnostic| diagnostic_has_evidence(
            diagnostic,
            "reference_kind",
            "ReadWrite"
        )),
        "expected a read-write diagnostic: {json:#?}"
    );
}

#[test]
fn comment_ignores_example_reports_one_visible_and_one_ignored_diagnostic() {
    let example_dir = repo_root().join("examples/comment-ignores");

    let check_json = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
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
    let visible = diagnostics_for_rule(&check_json, "local/no-denied-literals");
    assert_eq!(visible.len(), 1, "{check_json:#?}");
    assert_eq!(visible[0]["range"]["start_line"], 6);
    assert!(
        diagnostics_for_rule(&check_json, "polint/ignore-missing-reason").is_empty(),
        "{check_json:#?}"
    );

    let ignores_json = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
            .args([
                "ignores",
                "--format",
                "json",
                "--filter",
                "local/no-denied-literals",
                "--no-cache",
            ])
            .assert()
            .success(),
    );
    assert_eq!(
        ignores_json["summary"]["directives"], 1,
        "{ignores_json:#?}"
    );
    assert_eq!(ignores_json["summary"]["active"], 1);
    assert_eq!(ignores_json["summary"]["suppressed_diagnostics"], 1);
    assert_eq!(ignores_json["directives"][0]["line"], 2);
    assert_eq!(
        ignores_json["directives"][0]["suppressed"][0]["rule_id"],
        "local/no-denied-literals"
    );

    let stat = stdout_string(
        polint_cmd()
            .current_dir(&example_dir)
            .args(["ignores", "--stat", "--no-cache"])
            .assert()
            .success(),
    );
    assert!(stat.contains("1 directives, 1 active"), "{stat}");
    assert!(stat.contains("By rule"), "{stat}");

    let check_shortstat = stdout_string(
        polint_cmd()
            .current_dir(&example_dir)
            .args(["check", "--shortstat", "--no-cache", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        check_shortstat
            .contains("Scanned 1 file; 1 diagnostics; 1 suppressed by 1 ignore directives"),
        "{check_shortstat}"
    );

    let check_stat = stdout_string(
        polint_cmd()
            .current_dir(&example_dir)
            .args(["check", "--stat", "--no-cache", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(check_stat.contains("By language"), "{check_stat}");
    assert!(check_stat.contains("  ts: 1"), "{check_stat}");
    assert!(check_stat.contains("Ignores"), "{check_stat}");

    let check_json_with_stats = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
            .args([
                "check",
                "--format",
                "json",
                "--stat",
                "--shortstat",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostics_for_rule(&check_json_with_stats, "local/no-denied-literals").len(),
        1,
        "{check_json_with_stats:#?}"
    );
}

#[test]
fn check_with_local_rule_host_respects_positional_paths() {
    let example_dir = repo_root().join("examples/config-denied-literal");

    let json = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
            .args([
                "check",
                "query.ts",
                "--format",
                "json",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostic_files(&json, "local/no-denied-literals"),
        vec!["query.ts".to_string()]
    );

    let empty = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
            .args([
                "check",
                "README.md",
                "--format",
                "json",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert!(diagnostics(&empty).is_empty());
}

#[test]
fn check_with_local_rule_host_forwards_host_stage_log_to_stderr() {
    // A repo with `.polint/rules` runs its analysis inside the rule host, so the
    // host is the only process that writes `polint::kernel::stage` rows. They are
    // the documented way to see where a slow run spends its time, and they must
    // reach the caller rather than dying with the captured child stream.
    let example_dir = repo_root().join("examples/config-denied-literal");

    let output = polint_cmd()
        .current_dir(&example_dir)
        .env("RUST_LOG", "polint::kernel::stage=info")
        .args([
            "check",
            "query.ts",
            "--format",
            "json",
            "--no-cache",
            "--fail-on",
            "none",
        ])
        .output()
        .expect("run the local rule host with stage logging on");

    assert!(output.status.success(), "{output:#?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("stage done"),
        "the rule host's stage rows should reach the caller's stderr: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim_start().starts_with('{'),
        "stdout stays the report: {stdout}"
    );
}

#[test]
fn check_with_local_rule_host_can_emit_github_annotations() {
    let example_dir = repo_root().join("examples/config-denied-literal");

    let stdout = stdout_string(
        polint_cmd()
            .current_dir(&example_dir)
            .args([
                "check",
                "--format",
                "github",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert!(
        stdout.contains("::error file=query.ts,line="),
        "expected GitHub annotation output: {stdout}"
    );
    assert!(
        stdout.contains("title=local/no-denied-literals::Configured denied literal"),
        "expected rule id and message in annotation: {stdout}"
    );
}

#[test]
fn checked_in_multiple_rules_example_uses_one_rule_pack_crate() {
    let example_dir = repo_root().join("examples/multiple-rules");
    assert!(
        example_dir.join("README.md").exists(),
        "multiple-rules should document the rule-pack structure"
    );
    assert!(
        example_dir.join(".polint.toml").exists(),
        "multiple-rules should be runnable as a mini repository"
    );
    assert!(
        example_dir.join(".polint/rules/Cargo.toml").exists(),
        "multiple-rules should use one Cargo manifest for its rule pack"
    );
    assert!(
        example_dir
            .join(".polint/rules/src/no_raw_colors.rs")
            .exists(),
        "multiple-rules should keep no-raw-colors in its own module"
    );
    assert!(
        example_dir
            .join(".polint/rules/src/go_import_boundaries.rs")
            .exists(),
        "multiple-rules should keep go-import-boundaries in its own module"
    );
    assert!(
        !example_dir
            .join(".polint/rules/no-raw-colors/Cargo.toml")
            .exists(),
        "multiple-rules should not create one Cargo package per rule"
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(&example_dir)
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

    let actual_rules = diagnostics(&json)
        .iter()
        .filter_map(|diagnostic| diagnostic["rule_id"].as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        actual_rules,
        std::collections::BTreeSet::from(["local/go-import-boundaries", "local/no-raw-colors"]),
        "multiple-rules should emit diagnostics from both registered local rules: {json:#?}"
    );
    for file in ["Button.tsx", "handler.go"] {
        assert!(
            diagnostics(&json)
                .iter()
                .any(|diagnostic| diagnostic["file"] == file),
            "multiple-rules should report a diagnostic in {file}: {json:#?}"
        );
    }
}

#[test]
fn check_with_unknown_profile_is_an_error() {
    let example_dir = repo_root().join("examples/config-denied-literal");

    polint_cmd()
        .current_dir(&example_dir)
        .args(["check", "--profile", "missing", "--fail-on", "none"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "profile `missing` is not defined in .polint.toml",
        ));
}

#[test]
fn check_rejects_unknown_config_flag() {
    polint_cmd()
        .args(["check", "--config"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected argument '--config'"));
}

#[test]
fn check_ts_no_raw_colors_dedupes_real_jsx_attribute_literal() {
    let temp = tempfile::tempdir().unwrap();
    write_file(
        &temp.path().join(".polint.toml"),
        r##"
[profiles.phase6]
rules = ["local/no-raw-colors"]

[[rules.config]]
id = "local/no-raw-colors"
files = ["**/*.tsx"]
"##,
    );
    write_file(
        &temp.path().join("Button.tsx"),
        r##"
export function Button() {
  return <button data-color="#00ff00">Pay</button>;
}
"##,
    );

    let json = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase6",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let raw_color_diagnostics = diagnostics_for_rule(&json, "local/no-raw-colors");
    assert_eq!(
        raw_color_diagnostics.len(),
        1,
        "JSX attribute literal should be reported once: {raw_color_diagnostics:#?}"
    );
    assert!(diagnostic_has_evidence(
        raw_color_diagnostics[0],
        "literal",
        "#00ff00"
    ));
}

#[test]
fn check_json_without_config_is_parseable() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("component.tsx"),
        "export function Button() { return <button style={{ color: \"#ff00aa\" }}>Pay</button>; }",
    )
    .unwrap();

    let assert = polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Config not found").not());
    let json = stdout_json(assert);

    assert_eq!(diagnostics(&json).len(), 0);
}

#[test]
fn check_human_without_config_suggests_init() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("component.tsx"),
        "export const label = \"ok\";",
    )
    .unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--fail-on", "none"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Config not found. Run `polint init` to create .polint.toml.",
        ));
}

#[test]
fn profile_and_severity_override_affect_json_and_exit_code() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(".polint.toml"),
        r#"
[profiles.phase2]
rules = ["local/no-raw-colors"]

[[rules.config]]
id = "local/no-raw-colors"
severity = "info"
files = ["**/*.tsx"]
"#,
    )
    .unwrap();
    fs::write(
        temp.path().join("component.tsx"),
        "export const color = \"#ff00aa\";",
    )
    .unwrap();

    let json = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase2",
                "--format",
                "json",
                "--fail-on",
                "warn",
            ])
            .assert()
            .success(),
    );

    let diagnostic = diagnostics(&json)
        .iter()
        .find(|diagnostic| diagnostic["rule_id"] == "local/no-raw-colors")
        .unwrap();
    assert_eq!(diagnostic["severity"], "info");
}

mod capability_planning {
    use super::*;

    #[test]
    fn cfg_capability_remains_unsupported() {
        let temp = tempfile::tempdir().unwrap();
        write_plan_capability_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let diagnostic = diagnostics(&json)
            .iter()
            .find(|diagnostic| diagnostic["rule_id"] == "polint/capability")
            .unwrap_or_else(|| panic!("expected CFG capability diagnostic: {json:#?}"));
        assert!(
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("unsupported capability `cfg`")),
            "{diagnostic:#?}"
        );
        assert!(diagnostic_has_evidence(
            diagnostic,
            "rule",
            "local/needs-cfg"
        ));
    }

    #[test]
    fn call_graph_and_go_types_views_answer_an_outside_rule() {
        let temp = tempfile::tempdir().unwrap();
        write_typed_go_views_rule_repo(temp.path(), true);

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let reach = diagnostics_for_rule(&json, "local/handlers-reach-admin-gate");
        assert_eq!(reach.len(), 2, "{json:#?}");
        assert!(
            reach.iter().any(|diagnostic| {
                diagnostic["message"] == "HandleSave reaches requireAdmin"
                    && diagnostic_has_evidence(diagnostic, "path", "vta,static")
            }),
            "the interface call should resolve by variable-type analysis: {json:#?}"
        );
        assert!(
            reach.iter().any(|diagnostic| {
                diagnostic["message"] == "HandleList does not reach requireAdmin"
                    && diagnostic["severity"] == "error"
            }),
            "{json:#?}"
        );

        let constructors = diagnostics_for_rule(&json, "local/db-constructors");
        assert_eq!(constructors.len(), 1, "{json:#?}");
        assert_eq!(
            constructors[0]["message"],
            "NewRepo takes *example.com/views/src.DB as db"
        );
        assert!(diagnostic_has_evidence(
            constructors[0],
            "repo_fields",
            "db:*example.com/views/src.DB;Label:string:json:\"label\""
        ));
        assert!(diagnostic_has_evidence(
            constructors[0],
            "store_implementers",
            "example.com/views/src.Repo"
        ));

        let optional = diagnostics_for_rule(&json, "local/optional-types");
        assert_eq!(optional.len(), 1, "{json:#?}");
        assert_eq!(optional[0]["message"], "go types available: 3 fields");

        assert!(
            diagnostics_for_rule(&json, "polint/capability").is_empty(),
            "both views should be available with a go.mod: {json:#?}"
        );
    }

    #[test]
    fn a_file_nested_past_the_parser_limit_is_reported_and_the_rest_is_analysed() {
        let temp = tempfile::tempdir().unwrap();
        write_file(
            &temp.path().join(".polint.toml"),
            r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
        );
        write_phase41_rule_pack(
            temp.path(),
            r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::list_functions()])
}
"#,
            r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/list-functions", description = "Lists exported functions", severity = "warning")]
pub(crate) fn list_functions(ctx: &mut RuleCtx<'_>, functions: Functions<'_>) -> RuleResult {
    for function in functions.iter().filter(|function| function.is_exported) {
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            ctx.file_path(function.file),
            function.span.diagnostic_range(),
            format!("function {}", function.name),
        ));
    }
    Ok(())
}
"#,
        );
        let levels = 100_000;
        write_file(
            &temp.path().join("src/deep.js"),
            &format!(
                "export function inDeepJs() {{}}\nx = {}a{};\n",
                "(".repeat(levels),
                ")".repeat(levels)
            ),
        );
        write_file(
            &temp.path().join("src/deep.go"),
            &format!(
                "package p\n\nfunc InDeepGo() {{}}\n\nvar X = {}1{}\n",
                "(".repeat(levels),
                ")".repeat(levels)
            ),
        );
        write_file(
            &temp.path().join("src/ok.ts"),
            "export function shallow(): void {}\n",
        );

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        for (rule_id, file) in [("parser/ts", "src/deep.js"), ("parser/go", "src/deep.go")] {
            assert!(
                diagnostics(&json).iter().any(|diagnostic| {
                    diagnostic["rule_id"] == rule_id
                        && diagnostic["file"]
                            .as_str()
                            .is_some_and(|path| path_str_ends_with(path, file))
                        && diagnostic["message"]
                            .as_str()
                            .is_some_and(|message| message.contains("deeper than"))
                }),
                "{file} should be reported as nested past the limit: {json:#?}"
            );
        }
        let messages = diagnostics_for_rule(&json, "local/list-functions")
            .iter()
            .map(|diagnostic| {
                diagnostic["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(messages, ["function shallow"], "{json:#?}");
    }

    #[test]
    fn call_graph_follows_ts_imports_and_const_function_literals_for_an_outside_rule() {
        let temp = tempfile::tempdir().unwrap();
        write_ts_call_graph_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let mut messages = diagnostics_for_rule(&json, "local/handlers-reach-admin-gate")
            .iter()
            .map(|diagnostic| {
                diagnostic["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect::<Vec<_>>();
        messages.sort();
        assert_eq!(
            messages,
            [
                "handleAudit reaches requireAdmin",
                "handleList does not reach requireAdmin",
                "handleSave reaches requireAdmin",
            ],
            "{json:#?}"
        );
    }

    #[test]
    fn call_graph_gives_an_outside_rule_the_refined_edges_with_their_tiers() {
        let temp = tempfile::tempdir().unwrap();
        write_ts_refined_call_graph_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );
        let reached = |rule: &str| {
            let mut reached = diagnostics_for_rule(&json, rule)
                .iter()
                .map(|diagnostic| {
                    let weakest = diagnostic["evidence"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|evidence| evidence["label"] == "weakest")
                        .and_then(|evidence| evidence["value"].as_str())
                        .unwrap_or_default();
                    format!(
                        "{} ({weakest})",
                        diagnostic["message"].as_str().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>();
            reached.sort();
            reached
        };

        // A callback, a function passed as a parameter and a function stored on
        // an imported object all reach their gate exactly. The variable bound to
        // one of two functions reaches both, conservatively.
        assert_eq!(
            reached("local/handlers-reach-gates"),
            [
                "handleCallback reaches requireAdmin (exact)",
                "handleEither reaches requireAdmin (conservative)",
                "handleEither reaches requireOwner (conservative)",
                "handleImport reaches requireAdmin (exact)",
                "handleParameter reaches requireOwner (exact)",
            ],
            "{json:#?}"
        );
        // A rule that asks for exact edges never walks a conservative one.
        assert_eq!(
            reached("local/handlers-reach-gates-exactly"),
            [
                "handleCallback reaches requireAdmin (exact)",
                "handleImport reaches requireAdmin (exact)",
                "handleParameter reaches requireOwner (exact)",
            ],
            "{json:#?}"
        );
    }

    #[test]
    fn stored_package_graphs_external_consumer_cold_warm_repair_and_default_guard() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache_dir = tempfile::tempdir().unwrap();
        let store_dir = cache_dir.path().join("package-graphs").join("v1");

        write_file(
            &root.join("package.json"),
            r#"{"name":"ext-app","version":"1.0.0","type":"module"}"#,
        );
        write_file(
            &root.join("src/main.mjs"),
            r#"import { runExact, api } from "deplib";

function appPatch() {
  return 2;
}

export function entryExact() {
  return runExact();
}

export function entryConservative() {
  api.hook = appPatch;
  return api.run();
}
"#,
        );
        write_file(
            &root.join("node_modules/deplib/package.json"),
            r#"{"name":"deplib","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
        );
        write_file(
            &root.join("node_modules/deplib/index.mjs"),
            r#"function secretSink() {
  return 1;
}
export function runExact() {
  return secretSink();
}
export const api = {
  hook: secretSink,
  run() {
    return api.hook();
  },
};
"#,
        );

        write_phase41_rule_pack(
            root,
            r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![
        rule::app_reaches_dep_sink(),
        rule::app_reaches_dep_sink_exact(),
    ])
}
"#,
            r#"use polint::sdk::prelude::*;

fn precision_label(p: CallEdgePrecision) -> &'static str {
    match p {
        CallEdgePrecision::Exact => "exact",
        CallEdgePrecision::SetupAware => "setup_aware",
        CallEdgePrecision::Conservative => "conservative",
        _ => "heuristic",
    }
}

fn check_reaches(
    ctx: &mut RuleCtx<'_>,
    functions: &Functions<'_>,
    graph: CallGraph<'_>,
    walk: CallGraphWalk,
) {
    let Some(sink) = functions.iter().find(|f| f.name == "secretSink") else {
        return;
    };
    let sink_path = ctx.file_path(sink.file).to_string();
    let callers: Vec<_> = functions
        .iter()
        .filter(|f| {
            ctx.file_path(f.file).starts_with("src/") && f.name.starts_with("entry")
        })
        .collect();
    for caller in callers {
        let reach = graph.reachable(caller.id, walk);
        let Some(path) = reach.path_to(sink.id) else {
            continue;
        };
        let weakest = path
            .iter()
            .map(|e| e.precision)
            .max()
            .map_or("none", precision_label);
        ctx.report(
            Diagnostic::warning(
                ctx.rule_id(),
                ctx.file_path(caller.file),
                caller.span.diagnostic_range(),
                format!("{} reaches {}", caller.name, sink.name),
            )
            .with_evidence("target_path", sink_path.clone())
            .with_evidence("precision", weakest),
        );
    }
}

#[polint::rule(
    id = "local/app-reaches-dep-sink",
    description = "Reports app entrypoints reaching dependency sink.",
    severity = "warn"
)]
pub(crate) fn app_reaches_dep_sink(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    check_reaches(ctx, &functions, graph, CallGraphWalk::new(6));
    Ok(())
}

#[polint::rule(
    id = "local/app-reaches-dep-sink-exact",
    description = "Reports app entrypoints reaching dependency sink via exact-tier edges only.",
    severity = "warn"
)]
pub(crate) fn app_reaches_dep_sink_exact(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    let walk = CallGraphWalk::new(6).with_min_precision(CallEdgePrecision::SetupAware);
    check_reaches(ctx, &functions, graph, walk);
    Ok(())
}
"#,
        );

        let write_cfg = |package_graphs_line: &str| {
            write_file(
                &root.join(".polint.toml"),
                &format!(
                    "[workspace]\ninclude = [\"src/**\"]\nexclude = []\n\n[rules]\npaths = [\".polint/rules\"]\n\n[languages.ts]\n{package_graphs_line}entries = [\"src/main.mjs\"]\nloader = \"node\"\n"
                ),
            );
        };

        let extract_findings = |json: &serde_json::Value, rule: &str| -> Vec<String> {
            let mut rows: Vec<String> = diagnostics_for_rule(json, rule)
                .iter()
                .map(|d| {
                    let ev = |label: &str| {
                        d["evidence"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|e| e["label"] == label)
                            .and_then(|e| e["value"].as_str())
                            .unwrap_or_default()
                            .to_string()
                    };
                    format!(
                        "{}:{} [{}|{}]",
                        d["file"].as_str().unwrap_or_default(),
                        d["message"].as_str().unwrap_or_default(),
                        ev("target_path"),
                        ev("precision"),
                    )
                })
                .collect();
            rows.sort();
            rows
        };

        let run_check = |extra_args: &[&str]| {
            stdout_json(
                polint_cmd()
                    .current_dir(root)
                    .env("POLINT_CACHE_DIR", cache_dir.path())
                    .args(["check", "--format", "json", "--fail-on", "none"])
                    .args(extra_args)
                    .assert()
                    .success(),
            )
        };

        // 1. Default omitted and explicit false match and never create package-graphs store dir.
        write_cfg("");
        let unset_json = run_check(&[]);
        write_cfg("package_graphs = false\n");
        let false_json = run_check(&[]);
        assert!(
            !store_dir.exists(),
            "off by default must never create package-graphs dir"
        );
        assert_eq!(
            extract_findings(&unset_json, "local/app-reaches-dep-sink"),
            extract_findings(&false_json, "local/app-reaches-dep-sink")
        );
        assert_eq!(
            extract_findings(&unset_json, "local/app-reaches-dep-sink-exact"),
            extract_findings(&false_json, "local/app-reaches-dep-sink-exact")
        );

        let expected_all = vec![
            "src/main.mjs:entryConservative reaches secretSink [node_modules/deplib/index.mjs|conservative]"
                .to_string(),
            "src/main.mjs:entryExact reaches secretSink [node_modules/deplib/index.mjs|setup_aware]"
                .to_string(),
        ];
        let expected_exact = vec![
            "src/main.mjs:entryExact reaches secretSink [node_modules/deplib/index.mjs|setup_aware]"
                .to_string(),
        ];
        assert_eq!(
            extract_findings(&false_json, "local/app-reaches-dep-sink"),
            expected_all
        );
        assert_eq!(
            extract_findings(&false_json, "local/app-reaches-dep-sink-exact"),
            expected_exact
        );

        // 2. Opt-in cold run populates store dir and matches whole diagnostics.
        write_cfg("package_graphs = true\n");
        let cold_json = run_check(&[]);
        assert_eq!(
            extract_findings(&cold_json, "local/app-reaches-dep-sink"),
            expected_all
        );
        assert_eq!(
            extract_findings(&cold_json, "local/app-reaches-dep-sink-exact"),
            expected_exact
        );
        let stored_files: Vec<_> = std::fs::read_dir(&store_dir)
            .expect("store dir created")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "plpg"))
            .collect();
        assert_eq!(
            stored_files.len(),
            2,
            "expected app + deplib stored graphs: {stored_files:?}"
        );

        // 3. Opt-in warm run matches identically.
        let warm_json = run_check(&[]);
        assert_eq!(
            extract_findings(&warm_json, "local/app-reaches-dep-sink"),
            expected_all
        );
        assert_eq!(
            extract_findings(&warm_json, "local/app-reaches-dep-sink-exact"),
            expected_exact
        );

        // 4. Corrupt one stored .plpg file -> CLI repairs it cleanly and still matches.
        let mut bytes = std::fs::read(&stored_files[0]).expect("read stored graph");
        let len = bytes.len();
        bytes[len - 1] ^= 0xaa;
        std::fs::write(&stored_files[0], &bytes).expect("corrupt stored graph");
        let repaired_json = run_check(&[]);
        assert_eq!(
            extract_findings(&repaired_json, "local/app-reaches-dep-sink"),
            expected_all
        );
        assert_eq!(
            extract_findings(&repaired_json, "local/app-reaches-dep-sink-exact"),
            expected_exact
        );
        let repaired_bytes = std::fs::read(&stored_files[0]).expect("read repaired graph");
        assert_ne!(
            repaired_bytes, bytes,
            "corrupted graph file must be atomically repaired"
        );
    }

    #[test]
    fn entry_selection_preserves_unreadable_source_exit_codes_and_double_excluded_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache_dir = tempfile::tempdir().unwrap();
        let store_dir = cache_dir.path().join("package-graphs").join("v1");

        write_file(
            &root.join("package.json"),
            r#"{"name":"app","version":"1.0.0","type":"module","exports":"./dist/index.mjs"}"#,
        );
        write_file(
            &root.join("src/main.mjs"),
            "import './bad.mjs';\nexport function ok() { return 1; }\n",
        );
        write_file(
            &root.join("dist/index.mjs"),
            "export function excludedEntry() { return 2; }\n",
        );

        write_phase41_rule_pack(
            root,
            r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::noop_call_graph()])
}
"#,
            r#"use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/noop-call-graph",
    description = "Requests call graph without emitting rule findings",
    severity = "warn"
)]
pub fn noop_call_graph(_ctx: &mut RuleCtx<'_>, _graph: CallGraph<'_>) -> RuleResult {
    Ok(())
}
"#,
        );

        let run_raw = |cfg: &str| {
            write_file(&root.join(".polint.toml"), cfg);
            polint_cmd()
                .current_dir(root)
                .env("POLINT_CACHE_DIR", cache_dir.path())
                .args(["check", "--format", "json"])
                .output()
                .expect("run polint check")
        };

        // 1. Two excluded package entries pointing to the same excluded target must exit 0
        // with one workspace_exclude diagnostic, both with package_graphs omitted and true.
        write_file(&root.join("src/bad.mjs"), "export const v = 1;\n");
        for pg_line in ["", "package_graphs = true\n"] {
            let cfg = format!(
                r#"
[workspace]
exclude = ["dist/**"]

[rules]
paths = [".polint/rules"]

[languages.ts]
{pg_line}entries = ["src/main.mjs"]
package_entries = ["import:.", "require:."]
loader = "node"
"#
            );
            let output = run_raw(&cfg);
            assert!(
                output.status.success(),
                "double excluded package entries must exit 0 (pg={pg_line:?}): stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            let json: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("valid json");
            let ws_excludes: Vec<_> = json["diagnostics"]
                .as_array()
                .expect("diagnostics array")
                .iter()
                .filter(|d| {
                    d["rule_id"] == "polint/scope"
                        && d["evidence"].as_array().is_some_and(|ev| {
                            ev.iter().any(|e| {
                                e["label"] == "selection_filter"
                                    && e["value"] == "workspace_exclude"
                            })
                        })
                })
                .collect();
            assert_eq!(
                ws_excludes.len(),
                1,
                "expected one deduplicated workspace_exclude row (pg={pg_line:?}): {ws_excludes:?}"
            );
        }

        // Clean store dir before unreadable-source exit-code assertions.
        if store_dir.exists() {
            std::fs::remove_dir_all(&store_dir).unwrap();
        }

        // 2. Oversize selected source (>16 MiB) must exit 1 with polint/capability error under
        // default failure threshold (without --fail-on none), and publish no stored graph.
        let big = " ".repeat(16 * 1024 * 1024 + 1);
        std::fs::write(root.join("src/bad.mjs"), big).unwrap();
        for pg_line in ["", "package_graphs = true\n"] {
            let cfg = format!(
                r#"
[rules]
paths = [".polint/rules"]

[languages.ts]
{pg_line}entries = ["src/main.mjs"]
loader = "node"
"#
            );
            let output = run_raw(&cfg);
            assert_eq!(
                output.status.code(),
                Some(1),
                "oversize selected source must exit 1 (pg={pg_line:?}): stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let json: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("valid json");
            let has_cap_err = json["diagnostics"]
                .as_array()
                .expect("diagnostics array")
                .iter()
                .any(|d| d["rule_id"] == "polint/capability" && d["severity"] == "error");
            assert!(
                has_cap_err,
                "oversize source must emit polint/capability error (pg={pg_line:?}): {json}"
            );
            assert!(
                !store_dir.exists() || std::fs::read_dir(&store_dir).unwrap().next().is_none(),
                "oversize run must not publish any stored package graph"
            );
        }

        // 3. Invalid UTF-8 selected source (0xff) must exit 2 and publish no stored graph.
        std::fs::write(root.join("src/bad.mjs"), [0xff_u8]).unwrap();
        for pg_line in ["", "package_graphs = true\n"] {
            let cfg = format!(
                r#"
[rules]
paths = [".polint/rules"]

[languages.ts]
{pg_line}entries = ["src/main.mjs"]
loader = "node"
"#
            );
            let output = run_raw(&cfg);
            assert_eq!(
                output.status.code(),
                Some(2),
                "invalid UTF-8 selected source must exit 2 (pg={pg_line:?}): stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !store_dir.exists() || std::fs::read_dir(&store_dir).unwrap().next().is_none(),
                "invalid UTF-8 run must not publish any stored package graph"
            );
        }
    }

    #[test]
    fn routes_view_answers_an_outside_rule_with_repository_models() {
        let temp = tempfile::tempdir().unwrap();
        write_routes_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let routes = diagnostics_for_rule(&json, "local/mutating-routes-require-auth");
        assert_eq!(routes.len(), 2, "{json:#?}");
        assert!(
            routes.iter().any(|diagnostic| {
                diagnostic["message"] == "POST /api/items is authenticated"
                    && diagnostic["severity"] == "warn"
                    && diagnostic_has_evidence(diagnostic, "handler", "Server.create")
                    && diagnostic_has_evidence(
                        diagnostic,
                        "auth_field",
                        "example.com/routed/app.Server.Auth",
                    )
                    && diagnostic_has_evidence(diagnostic, "complete", "true")
            }),
            "the group's middleware and the repository's pass-through model apply: {json:#?}"
        );
        assert!(
            routes.iter().any(|diagnostic| {
                diagnostic["message"] == "POST /webhook does not require authentication"
                    && diagnostic["severity"] == "error"
                    && diagnostic_has_evidence(diagnostic, "handler", "Server.webhook")
            }),
            "a route registered before the group has none of its middleware: {json:#?}"
        );

        let optional = diagnostics_for_rule(&json, "local/optional-routes");
        assert_eq!(optional.len(), 1, "{json:#?}");
        assert_eq!(optional[0]["message"], "routes available: 3");
        assert!(
            diagnostics_for_rule(&json, "polint/capability").is_empty(),
            "{json:#?}"
        );
        assert!(
            diagnostics_for_rule(&json, "polint/route-model").is_empty(),
            "{json:#?}"
        );
    }

    /// Go data flow is answered from the typed frontend's flow programs. A
    /// Go-only repository without a `go.mod` loads no package, so the rule is
    /// blocked with the setup diagnostic instead of running against no
    /// program and reporting nothing.
    #[test]
    fn dataflow_rules_need_a_module_root_on_a_go_only_scan() {
        let temp = tempfile::tempdir().unwrap();
        write_dataflow_rule_repo(temp.path());
        std::fs::remove_file(temp.path().join("go.mod")).unwrap();

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        assert!(
            diagnostics_for_rule(&json, "local/request-to-sql").is_empty(),
            "a blocked rule reports nothing: {json:#?}"
        );
        // The dependency capabilities (`module_graph`, `resolved_imports`)
        // report their own setup rows without a module root; the data-flow
        // row is the one this test is about.
        let capability = diagnostics_for_rule(&json, "polint/capability")
            .into_iter()
            .filter(|diagnostic| diagnostic_has_evidence(diagnostic, "capability", "dataflow"))
            .collect::<Vec<_>>();
        assert_eq!(capability.len(), 1, "{json:#?}");
        assert!(
            capability[0]["message"]
                .as_str()
                .is_some_and(|message| message.contains("`dataflow`")
                    && message.contains("loaded no package")),
            "{json:#?}"
        );
        assert!(diagnostic_has_evidence(
            capability[0],
            "status",
            "setup_missing"
        ));
        assert!(diagnostic_has_evidence(
            capability[0],
            "rule",
            "local/request-to-sql"
        ));
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn ts_flows_report_a_value_that_leaves_and_scope_the_dominance_budget_to_control_flow() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write_file(
            &root.join(".polint.toml"),
            "[workspace]\ninclude = [\"src/**\"]\n[rules]\npaths = [\".polint/rules\"]\n",
        );
        write_file(
            &root.join("src/app.ts"),
            "export function run(url: string) { if (url) return fetch(url); }\n",
        );
        write_phase41_rule_pack(
            root,
            r#"mod rule;
fn main() -> std::process::ExitCode {
    polint::runner::run_cli(vec![rule::coverage()])
}
"#,
            r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/coverage", description = "Report query coverage", severity = "warn")]
pub(crate) fn coverage(
    ctx: &mut RuleCtx<'_>,
    flow: DataFlow<'_>,
    _graph: CallGraph<'_>,
    _control: ControlFlow<'_>,
) -> RuleResult {
    let spec = FlowSpec::new()
        .source(FlowSource::call_result("fetch"))
        .sink(FlowSink::call("eval"));
    let answer = flow.flows(&spec);
    let scope = ctx.completeness();
    let bounded = ["call_graph", "dataflow", "control_flow"]
        .into_iter()
        .filter(|cap| scope.status_for(cap) == CapabilityCompletenessStatus::BudgetExceeded)
        .collect::<Vec<_>>().join(",");
    ctx.report(Diagnostic::warning(
        ctx.rule_id(), "<workspace>", DiagnosticRange::point(1, 1),
        format!("flows={} complete={} unknowns={:?} bounded={bounded}",
            answer.flows.len(), answer.is_complete(), answer.unknowns),
    ));
    Ok(())
}
"#,
        );
        let json = stdout_json(
            polint_cmd()
                .current_dir(root)
                .env("POLINT_CFG_MAX_DOMINANCE_PAIRS", "1")
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );
        let reports = diagnostics_for_rule(&json, "local/coverage");
        assert_eq!(reports.len(), 1, "{json:#?}");
        assert_eq!(
            reports[0]["message"],
            "flows=0 complete=false unknowns=[LeavesProgram { function: \"src/app.ts#run\", line: 1, callee: None }] bounded=control_flow",
            "the result of `fetch` goes to a caller the program does not show"
        );
        assert!(
            diagnostics_for_rule(&json, "polint/resource-budget")
                .iter()
                .any(|d| diagnostic_has_evidence(d, "budget", "cfg_dominance_pairs")),
            "{json:#?}"
        );
    }

    #[test]
    fn dataflow_flows_answer_an_outside_rule_over_plain_javascript() {
        let temp = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        write_ts_dataflow_rule_repo(temp.path());
        let check = |options: &[&str]| {
            stdout_json(
                polint_cmd()
                    .current_dir(temp.path())
                    .env("POLINT_CACHE_DIR", cache_dir.path())
                    .args(["check", "--format", "json", "--fail-on", "none"])
                    .args(options)
                    .assert()
                    .success(),
            )
        };
        let stored = || {
            let store = cache_dir.path().join("package-graphs/v1");
            let mut graphs: Vec<_> = std::fs::read_dir(store)
                .into_iter()
                .flatten()
                .map(|entry| entry.expect("a stored file").path())
                .filter(|path| path.extension().is_some_and(|ending| ending == "plpg"))
                .collect();
            graphs.sort();
            graphs
        };
        let json = check(&["--no-cache"]);
        assert!(stored().is_empty(), "nothing is stored without a cache");
        let same = |run: &str| {
            assert_eq!(check(&[])["diagnostics"], json["diagnostics"], "{run}");
        };
        same("writing the graphs changes no flow");
        let graphs = stored();
        assert_eq!(graphs.len(), 2, "the server and the package: {graphs:?}");
        same("reading the graphs changes no flow");
        // A run that reads a graph finds and repairs a damaged one.
        let mut damaged = std::fs::read(&graphs[0]).expect("a stored graph");
        *damaged.last_mut().expect("a graph has bytes") ^= 0xaa;
        std::fs::write(&graphs[0], &damaged).expect("damage the graph");
        same("repairing a graph changes no flow");
        let repaired = std::fs::read(&graphs[0]).expect("the graph again");
        assert_ne!(repaired, damaged, "the stored graph was read");

        let reports = diagnostics_for_rule(&json, "local/request-to-sql");
        let flows = reports
            .iter()
            .filter(|report| report["severity"] == "error")
            .collect::<Vec<_>>();
        assert_eq!(flows.len(), 3, "a number is no SQL text: {json:#?}");
        assert_eq!(
            flows[0]["message"],
            "request data builds SQL text in src/handlers.js#find"
        );
        assert!(
            diagnostic_has_evidence(flows[0], "flow_precision", "heuristic"),
            "only the parameters' names say that this is a request: {json:#?}"
        );
        assert!(
            flows.iter().any(|flow| flow["file"] == "src/labels.js"),
            "a flow goes through the package: {json:#?}"
        );
        let steps = flows[0]["evidence_v1"]["paths"][0]["edges"]
            .as_array()
            .unwrap_or_else(|| panic!("the flow has its steps: {json:#?}"))
            .iter()
            .map(|edge| edge["location"]["range"]["start_line"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!((steps.first(), steps.last()), (Some(&9), Some(&5)));
        let summary = reports
            .iter()
            .find(|report| report["severity"] == "warn" || report["severity"] == "warning")
            .and_then(|report| report["message"].as_str())
            .unwrap_or_else(|| panic!("the rule says what is unknown: {json:#?}"));
        assert!(summary.starts_with("complete: false"), "{summary}");
        assert!(
            summary.contains("into some-package#clean"),
            "a package without a model on the way is named: {summary}"
        );
        assert!(
            summary.contains("line 4 from an unknown origin"),
            "a handler no model knows is not called clean: {summary}"
        );
        let problems = diagnostics_for_rule(&json, "polint/flow-model");
        assert_eq!(problems.len(), 1, "{json:#?}");
        assert!(
            problems[0]["message"]
                .as_str()
                .is_some_and(|message| message.contains("ts_flow_sink 1: unknown field `argument`")),
            "{json:#?}"
        );
    }

    /// Two saves go through one package. Each value reaches the function its own call was
    /// given, and a rule for the app's files sees where.
    #[test]
    fn dataflow_flows_go_through_the_packages_the_settings_name() {
        let temp = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let root = temp.path();
        write_ts_dataflow_rule_repo(root);
        for unused in ["labels", "koa", "routes"] {
            std::fs::remove_file(root.join(format!("src/{unused}.js"))).expect("remove a file");
        }
        write_file(
            &root.join("node_modules/save-later/package.json"),
            r#"{"name":"save-later","version":"1.0.0","type":"module","exports":"./dist/index.js"}"#,
        );
        write_file(
            &root.join("node_modules/save-later/dist/index.js"),
            r#"class Job {
  #run;
  constructor(run) { this.#run = run; }
  start(value) { this.value = value; return this.#run(this.value); }
}
export function job(run) { return new Job(run); }
"#,
        );
        write_file(
            &root.join("src/handlers.js"),
            r#"import db from "some-database";
import { job } from "save-later";

export function search(req, res) {
  const byName = job((name) => db.query(name));
  const count = job((text) => res.send(text));
  byName.start(req.query.name);
  count.start("none");
}
"#,
        );
        let check = |package_graphs: &str| {
            write_file(
                &root.join(".polint.toml"),
                &format!(
                    "[workspace]\ninclude = [\"src/**\"]\nexclude = [\"**/dist/**\"]\n\n\
                     [rules]\npaths = [\".polint/rules\"]\n\n\
                     [languages.ts]\npackage_graphs = {package_graphs}\n"
                ),
            );
            stdout_json(
                polint_cmd()
                    .current_dir(root)
                    .env("POLINT_CACHE_DIR", cache_dir.path())
                    .args(["check", "--format", "json", "--fail-on", "none"])
                    .assert()
                    .success(),
            )
        };
        let flows = |json: &serde_json::Value| -> Vec<serde_json::Value> {
            diagnostics_for_rule(json, "local/request-to-sql")
                .into_iter()
                .filter(|report| report["severity"] == "error")
                .cloned()
                .collect()
        };
        assert_eq!(
            flows(&check("false")).len(),
            0,
            "the package is outside code"
        );

        let named = check(r#"["save-later"]"#);
        let found = flows(&named);
        assert_eq!(found.len(), 1, "{named:#?}");
        assert_eq!(found[0]["file"], "src/handlers.js");
        assert_eq!(found[0]["range"]["start_line"], 5, "{:#?}", found[0]);
        // Only the names of the parameters say that this is a request.
        assert!(diagnostic_has_evidence(
            &found[0],
            "flow_precision",
            "heuristic"
        ));
        let again = check(r#"["save-later"]"#);
        assert_eq!(
            named["diagnostics"], again["diagnostics"],
            "from the stored graphs"
        );

        let misspelled = check(r#"["save-latr"]"#);
        assert_eq!(flows(&misspelled).len(), 0);
        let said = diagnostics_for_rule(&misspelled, "polint/scope");
        let said = said.iter().filter_map(|report| report["message"].as_str());
        assert_eq!(said.filter(|it| it.contains("`save-latr`")).count(), 1);
    }

    #[test]
    fn dataflow_flows_answer_an_outside_rule_with_repository_models() {
        let temp = tempfile::tempdir().unwrap();
        write_dataflow_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let flows = diagnostics_for_rule(&json, "local/request-to-sql")
            .into_iter()
            .filter(|diagnostic| diagnostic["severity"] == "error")
            .collect::<Vec<_>>();
        assert_eq!(
            flows.len(),
            1,
            "only the formatted query is a flow: {json:#?}"
        );
        assert_eq!(
            flows[0]["message"],
            "request data builds SQL text in (*example.com/flows/app.Store).find"
        );
        assert!(diagnostic_has_evidence(
            flows[0],
            "source_function",
            "(*example.com/flows/app.Store).Search"
        ));
        assert!(
            diagnostic_has_evidence(flows[0], "flow_precision", "conservative"),
            "fmt.Sprintf is a library function, so the flow is conservative: {json:#?}"
        );
        assert!(
            diagnostics_for_rule(&json, "local/request-to-sql")
                .iter()
                .any(|diagnostic| diagnostic["message"] == "complete: true"),
            "{json:#?}"
        );
        assert!(
            diagnostics_for_rule(&json, "polint/capability").is_empty(),
            "{json:#?}"
        );
        assert!(
            diagnostics_for_rule(&json, "polint/flow-model").is_empty(),
            "{json:#?}"
        );

        let sarif = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "sarif", "--fail-on", "none"])
                .assert()
                .success(),
        );
        let located = sarif["runs"][0]["results"]
            .as_array()
            .expect("sarif results")
            .iter()
            .filter(|result| {
                result["ruleId"] == "local/request-to-sql" && result["level"] == "error"
            })
            .flat_map(|result| {
                result["codeFlows"][0]["threadFlows"][0]["locations"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        assert!(
            located.len() >= 2,
            "the flow's path is a code flow from the request read to the query: {sarif:#?}"
        );
        assert!(located.iter().all(|location| {
            location["location"]["physicalLocation"]["artifactLocation"]["uri"]
                .as_str()
                .is_some_and(|uri| uri.ends_with("app/store.go"))
        }));
    }

    #[test]
    fn go_types_need_a_module_root_and_optional_requests_run_without_one() {
        let temp = tempfile::tempdir().unwrap();
        write_typed_go_views_rule_repo(temp.path(), false);

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let optional = diagnostics_for_rule(&json, "local/optional-types");
        assert_eq!(optional.len(), 1, "{json:#?}");
        assert_eq!(optional[0]["message"], "go types unavailable");

        assert!(
            diagnostics_for_rule(&json, "local/db-constructors").is_empty(),
            "a rule requiring GoTypes must not run on unloaded types: {json:#?}"
        );
        assert!(
            diagnostics_for_rule(&json, "polint/capability")
                .iter()
                .any(|diagnostic| {
                    diagnostic_has_evidence(diagnostic, "rule", "local/db-constructors")
                        && diagnostic_has_evidence(diagnostic, "capability", "go_types")
                        && diagnostic_has_evidence(diagnostic, "status", "setup_missing")
                }),
            "{json:#?}"
        );
    }

    #[test]
    fn check_reports_unsupported_reserved_capability() {
        let temp = tempfile::tempdir().unwrap();
        write_plan_capability_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let diagnostic = diagnostics(&json)
            .iter()
            .find(|diagnostic| diagnostic["rule_id"] == "polint/capability")
            .unwrap_or_else(|| panic!("expected capability diagnostic: {json:#?}"));
        assert!(
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("unsupported capability `cfg`")),
            "{diagnostic:#?}"
        );
        assert!(
            diagnostic["help"]
                .as_str()
                .is_some_and(|help| help.contains("docs/facts/capability-plans.md")),
            "{diagnostic:#?}"
        );
        assert!(diagnostic_has_evidence(
            diagnostic,
            "rule",
            "local/needs-cfg"
        ));
    }

    #[test]
    fn check_only_rule_keeps_selected_capability_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        write_plan_capability_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args([
                    "check",
                    "--format",
                    "json",
                    "--only-rule",
                    "local/needs-cfg",
                ])
                .assert()
                .failure(),
        );

        let diagnostics = diagnostics(&json);
        assert_eq!(diagnostics.len(), 1, "{json:#?}");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic["rule_id"], "polint/capability");
        assert!(
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("unsupported capability `cfg`")),
            "{diagnostic:#?}"
        );
        assert!(diagnostic_has_evidence(
            diagnostic,
            "rule",
            "local/needs-cfg"
        ));
    }

    #[test]
    fn relationship_capability_rule_runs_on_empty_repo() {
        let temp = tempfile::tempdir().unwrap();
        write_relationship_capability_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        assert!(
            diagnostics(&json)
                .iter()
                .all(|diagnostic| diagnostic["rule_id"] != "polint/capability"),
            "{json:#?}"
        );
        assert!(
            diagnostics(&json)
                .iter()
                .any(|diagnostic| diagnostic["rule_id"] == "local/relationships-available"),
            "{json:#?}"
        );
    }

    #[test]
    fn provider_setup_missing_support_blocks_requesting_rule() {
        let temp = tempfile::tempdir().unwrap();
        write_go_relationship_setup_missing_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        assert!(
            diagnostics(&json)
                .iter()
                .all(|diagnostic| diagnostic["rule_id"] != "local/go-relationships"),
            "{json:#?}"
        );
        let diagnostic = diagnostics(&json)
            .iter()
            .find(|diagnostic| diagnostic["rule_id"] == "polint/capability")
            .unwrap_or_else(|| panic!("expected capability diagnostic: {json:#?}"));
        assert!(
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("required setup is missing")),
            "{diagnostic:#?}"
        );
        assert!(diagnostic_has_evidence(
            diagnostic,
            "status",
            "setup_missing"
        ));
    }

    #[test]
    fn symbol_provider_support_allows_requesting_rule_before_supported_rules() {
        let temp = tempfile::tempdir().unwrap();
        write_symbol_capability_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        assert!(
            diagnostics_for_rule(&json, "local/needs-references")
                .iter()
                .any(|diagnostic| diagnostic_has_evidence(diagnostic, "reference_count", "2")),
            "supported symbol providers should allow the requesting rule to run: {json:#?}"
        );
        assert!(
            diagnostics(&json)
                .iter()
                .all(|diagnostic| diagnostic["rule_id"] != "polint/capability"),
            "supported TS symbol/reference providers should not emit capability diagnostics: {json:#?}"
        );
    }

    #[test]
    fn a_rule_that_examined_operations_reports_them_and_the_providers_that_ran() {
        let temp = tempfile::tempdir().unwrap();
        write_control_flow_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let summary = &json["summary"];
        let rule = summary["rules"]
            .as_array()
            .and_then(|rules| rules.first())
            .unwrap_or_else(|| panic!("expected a rule row: {json:#?}"));
        assert_eq!(rule["outcome"], "analyzed");
        assert_eq!(
            rule["observed_events"], 1,
            "the rule examined one protected operation: {json:#?}"
        );
        let providers = summary["providers"]
            .as_array()
            .unwrap_or_else(|| panic!("expected provider rows: {json:#?}"));
        let semantic = providers
            .iter()
            .find(|provider| provider["provider_id"] == "polint.go.semantic")
            .unwrap_or_else(|| panic!("expected a Go semantic provider row: {json:#?}"));
        // `--format json` is byte-stable across runs, so it carries the
        // sidecar's workload but not its wall time or heap.
        assert!(
            semantic.get("elapsed_ms").is_none(),
            "the deterministic report must not carry wall time: {json:#?}"
        );
        assert!(
            semantic["counts"]["go_semantic.packages"]
                .as_u64()
                .is_some(),
            "the deterministic report should carry the sidecar workload: {json:#?}"
        );
        assert!(
            semantic["counts"]
                .as_object()
                .is_some_and(|counts| counts.keys().all(|key| !key.ends_with("elapsed_ms"))),
            "the deterministic report must not carry per-stage timings: {json:#?}"
        );
        assert_eq!(json["version"], 2);
    }

    #[test]
    fn the_run_summary_keeps_the_json_report_byte_stable_across_runs() {
        let temp = tempfile::tempdir().unwrap();
        write_control_flow_rule_repo(temp.path());

        let run = || {
            stdout_string(
                polint_cmd()
                    .current_dir(temp.path())
                    .args(["check", "--format", "json", "--fail-on", "none"])
                    .assert()
                    .success(),
            )
        };

        assert_eq!(
            run(),
            run(),
            "a run summary carrying provider rows must not make the report vary"
        );
    }

    #[test]
    fn a_rule_blocked_by_a_failed_provider_names_it_and_fails_the_run() {
        let temp = tempfile::tempdir().unwrap();
        write_control_flow_rule_repo(temp.path());
        let missing_frontend = temp.path().join("missing-polint-go-frontend");

        let assertion = polint_cmd()
            .current_dir(temp.path())
            .env("POLINT_GO_FRONTEND", &missing_frontend)
            .args(["check", "--format", "json", "--fail-on", "error"])
            .assert()
            .failure();
        let json = stdout_json(assertion);

        let rule = json["summary"]["rules"]
            .as_array()
            .and_then(|rules| rules.first())
            .unwrap_or_else(|| panic!("expected a rule row: {json:#?}"));
        assert_eq!(rule["outcome"], "capability_blocked");
        assert_eq!(rule["observed_events"], 0);
        assert!(
            rule["blocking_providers"]
                .as_array()
                .is_some_and(|providers| !providers.is_empty()),
            "a blocked rule must name the providers that blocked it: {json:#?}"
        );
        assert!(
            json["summary"]["providers"]
                .as_array()
                .is_some_and(|providers| providers.iter().any(|provider| {
                    provider["provider_id"] == "polint.go.semantic"
                        && provider["status"] != "succeeded"
                })),
            "the failing provider must appear with a non-success status: {json:#?}"
        );
    }

    #[test]
    fn narrow_rule_scope_with_a_cross_file_capability_reports_a_scope_note() {
        let temp = tempfile::tempdir().unwrap();
        write_narrow_scope_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let scope = diagnostics(&json)
            .iter()
            .find(|diagnostic| diagnostic["rule_id"] == "polint/scope")
            .cloned()
            .unwrap_or_else(|| panic!("expected a polint/scope note: {json:#?}"));
        assert_eq!(scope["severity"], "info");
        assert!(diagnostic_has_evidence(&scope, "files_in_scope", "1"));
        assert!(diagnostic_has_evidence(&scope, "analyzed_files", "2"));
        assert!(diagnostic_has_evidence(
            &scope,
            "cross_file_capabilities",
            "references"
        ));
    }

    #[test]
    fn a_rule_scope_matching_every_analyzed_file_reports_no_scope_note() {
        let temp = tempfile::tempdir().unwrap();
        write_symbol_capability_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        assert!(
            diagnostics(&json)
                .iter()
                .all(|diagnostic| diagnostic["rule_id"] != "polint/scope"),
            "an unnarrowed rule scope should not produce a scope note: {json:#?}"
        );
    }

    #[test]
    fn kernel_delegation_preserves_existing_rule_facts() {
        let runner_source =
            fs::read_to_string(repo_root().join("crates/polint/src/runner/mod.rs")).unwrap();
        let cli_source =
            fs::read_to_string(repo_root().join("crates/polint/src/cli/mod.rs")).unwrap();
        assert!(
            runner_source.contains("AnalysisKernel::run") && runner_source.contains("KernelInput"),
            "runner analysis path must delegate through AnalysisKernel"
        );
        assert!(
            cli_source.contains("AnalysisKernel::run") && cli_source.contains("KernelInput"),
            "parent CLI analysis path must delegate through AnalysisKernel"
        );

        let temp = tempfile::tempdir().unwrap();
        write_external_symbol_rule_repo(
            temp.path(),
            r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/kernel-fact-probe",
    description = "Reads facts after kernel delegation.",
    severity = "warn"
)]
fn kernel_fact_probe(
    ctx: &mut RuleCtx<'_>,
    file_metrics: FileMetrics<'_>,
    function_metrics: FunctionMetrics<'_>,
    complexity_metrics: ComplexityMetrics<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    let Some(symbol) = symbols.by_name("answer").next() else {
        return Ok(());
    };
    let _reference_count = references.iter().count();
    let file = symbol
        .file
        .map(|file| ctx.file_path(file))
        .unwrap_or_else(|| "<workspace>".to_string());

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            file,
            DiagnosticRange::point(1, 1),
            "kernel delegation preserved rule-visible facts",
        )
        .with_evidence("file_metrics", file_metrics.iter().count().to_string())
        .with_evidence("function_metrics", function_metrics.iter().count().to_string())
        .with_evidence("complexity_metrics", complexity_metrics.iter().count().to_string())
        .with_evidence("symbol", symbol.name.clone()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![kernel_fact_probe()])
}
"#,
        );
        write_file(
            &temp.path().join("src/app.ts"),
            "export function answer() { return 42; }\n",
        );

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let diagnostics = diagnostics_for_rule(&json, "local/kernel-fact-probe");
        assert_eq!(diagnostics.len(), 1, "{json:#?}");
        let diagnostic = diagnostics[0];
        assert!(diagnostic_has_evidence(diagnostic, "file_metrics", "1"));
        assert!(diagnostic_has_evidence(diagnostic, "function_metrics", "1"));
        assert!(diagnostic_has_evidence(
            diagnostic,
            "complexity_metrics",
            "1"
        ));
        assert!(diagnostic_has_evidence(diagnostic, "symbol", "answer"));
    }

    #[test]
    fn kernel_metadata_preserves_public_check_behavior() {
        let temp = tempfile::tempdir().unwrap();
        write_external_symbol_rule_repo(
            temp.path(),
            r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/kernel-metadata-public-probe",
    description = "Reads public facts after kernel metadata checks.",
    severity = "warn"
)]
fn kernel_metadata_public_probe(
    ctx: &mut RuleCtx<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
) -> RuleResult {
    let Some(symbol) = symbols
        .by_name("answer")
        .find(|symbol| symbol.kind == SymbolKind::Function)
    else {
        return Ok(());
    };
    let reference_count = references.to(symbol.id).count();
    let file = symbol
        .file
        .map(|file| ctx.file_path(file))
        .unwrap_or_else(|| "<workspace>".to_string());

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            file,
            DiagnosticRange::point(1, 1),
            "kernel metadata preserved public symbol facts",
        )
        .with_evidence("symbol_name", symbol.name.clone())
        .with_evidence("symbol_stable_key", symbols.stable_key(symbol).to_string())
        .with_evidence("reference_count", reference_count.to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![kernel_metadata_public_probe()])
}
"#,
        );
        write_file(
            &temp.path().join("src/app.ts"),
            r#"export function answer() {
  return 42;
}

export const value = answer();
"#,
        );

        let run = || {
            stdout_string(
                polint_cmd()
                    .current_dir(temp.path())
                    .args(["check", "--format", "json", "--fail-on", "none"])
                    .assert()
                    .success(),
            )
        };
        let first = run();
        let second = run();
        assert_eq!(first, second);

        let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&first)
            .unwrap_or_else(|error| {
                panic!("stdout was not a public PolintReport: {error}\n{first}")
            });
        assert!(
            report
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.rule_id != "polint/internal"),
            "clean repo should not expose internal diagnostics: {report:#?}"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.rule_id != "polint/capability"),
            "public symbol/reference flow should not emit capability diagnostics: {report:#?}"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.rule_id == "local/kernel-metadata-public-probe"),
            "external public SDK rule should run: {report:#?}"
        );

        for metadata_key in ["producer_id", "layer_id", "confidence", "validation"] {
            assert!(
                !first.contains(&format!("\"{metadata_key}\"")),
                "public JSON must not include metadata-only key `{metadata_key}`:\n{first}"
            );
        }
    }

    fn symbol_reference_id_evidence(
        report: &polint::sdk::prelude::PolintReport,
    ) -> Vec<(String, String, String, String, String)> {
        report
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.rule_id == "local/stable-symbol-reference")
            .map(|diagnostic| {
                (
                    evidence_value(diagnostic, "symbol_id"),
                    evidence_value(diagnostic, "reference_id"),
                    evidence_value(diagnostic, "reference_target"),
                    evidence_value(diagnostic, "reference_status"),
                    evidence_value(diagnostic, "reference_precision"),
                )
            })
            .collect()
    }

    fn evidence_value(diagnostic: &polint::sdk::prelude::Diagnostic, label: &str) -> String {
        diagnostic
            .evidence
            .iter()
            .find(|evidence| evidence.label == label)
            .unwrap_or_else(|| panic!("missing evidence `{label}` in {diagnostic:#?}"))
            .value
            .clone()
    }

    fn run_symbol_reference_cache_check(root: &Path) -> polint::sdk::prelude::PolintReport {
        let raw = stdout_string(
            polint_cmd()
                .current_dir(root)
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );
        serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("stdout was not a PolintReport: {error}\n{raw}"))
    }

    fn run_external_symbol_reference_check(root: &Path) -> polint::sdk::prelude::PolintReport {
        let raw = stdout_string(
            polint_cmd()
                .current_dir(root)
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );
        serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("stdout was not a PolintReport: {error}\n{raw}"))
    }

    fn assert_written_external_symbol_rule_is_public(root: &Path) {
        let source = fs::read_to_string(root.join(".polint/rules/src/main.rs")).unwrap();
        assert_public_symbol_rule_source(&source);
    }

    fn report_diagnostics_for_rule<'a>(
        report: &'a polint::sdk::prelude::PolintReport,
        rule_id: &str,
    ) -> Vec<&'a polint::sdk::prelude::Diagnostic> {
        report
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.rule_id == rule_id)
            .collect()
    }

    fn assert_no_capability_diagnostics(report: &polint::sdk::prelude::PolintReport) {
        assert!(
            report_diagnostics_for_rule(report, "polint/capability").is_empty(),
            "public symbol/reference facts should not emit capability diagnostics: {report:#?}"
        );
    }

    fn diagnostic_cases(diagnostics: &[&polint::sdk::prelude::Diagnostic]) -> Vec<String> {
        diagnostics
            .iter()
            .map(|diagnostic| evidence_value(diagnostic, "case"))
            .collect()
    }

    fn diagnostic_for_case<'a>(
        diagnostics: &'a [&polint::sdk::prelude::Diagnostic],
        case: &str,
    ) -> &'a polint::sdk::prelude::Diagnostic {
        diagnostics
            .iter()
            .copied()
            .find(|diagnostic| evidence_value(diagnostic, "case") == case)
            .unwrap_or_else(|| panic!("missing diagnostic case `{case}` in {diagnostics:#?}"))
    }

    fn evidence_snapshot(
        report: &polint::sdk::prelude::PolintReport,
        rule_id: &str,
    ) -> Vec<Vec<(String, String)>> {
        report_diagnostics_for_rule(report, rule_id)
            .iter()
            .map(|diagnostic| {
                diagnostic
                    .evidence
                    .iter()
                    .map(|evidence| (evidence.label.clone(), evidence.value.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn symbol_reference_cache_and_setup_keeps_stable_ids_across_cached_runs() {
        let temp = tempfile::tempdir().unwrap();
        write_symbol_reference_cache_rule_repo(temp.path());

        let first = run_symbol_reference_cache_check(temp.path());
        assert!(
            !cache_json_file_names(temp.path()).is_empty(),
            "first run should write cache entries"
        );
        let second = run_symbol_reference_cache_check(temp.path());

        let first_ids = symbol_reference_id_evidence(&first);
        let second_ids = symbol_reference_id_evidence(&second);
        assert!(
            !first_ids.is_empty(),
            "expected rule-reported symbol/reference ID evidence: {first:#?}"
        );
        assert_eq!(first_ids, second_ids);
        assert!(first_ids.iter().all(
            |(_symbol_id, _reference_id, reference_target, status, precision)| {
                reference_target != "none" && status == "Resolved" && precision == "ExactLocal"
            }
        ));
    }

    #[test]
    fn symbol_reference_cache_and_setup_reports_go_setup_missing() {
        let temp = tempfile::tempdir().unwrap();
        write_go_symbol_setup_missing_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        assert!(
            diagnostics_for_rule(&json, "local/go-symbols").is_empty(),
            "setup-missing Go symbol support must block the requesting rule: {json:#?}"
        );
        let capability_diagnostics = diagnostics_for_rule(&json, "polint/capability");
        assert!(
            capability_diagnostics.iter().any(|diagnostic| {
                diagnostic_has_evidence(diagnostic, "capability", "symbols")
                    && diagnostic_has_evidence(diagnostic, "language", "Go")
                    && diagnostic_has_evidence(diagnostic, "status", "setup_missing")
            }),
            "expected setup-missing symbols diagnostic: {json:#?}"
        );
        assert!(
            capability_diagnostics.iter().any(|diagnostic| {
                diagnostic_has_evidence(diagnostic, "capability", "references")
                    && diagnostic_has_evidence(diagnostic, "language", "Go")
                    && diagnostic_has_evidence(diagnostic, "status", "setup_missing")
            }),
            "expected setup-missing references diagnostic: {json:#?}"
        );
    }

    #[test]
    fn external_rule_consumes_ts_symbols_and_references_through_public_sdk() {
        let temp = tempfile::tempdir().unwrap();
        write_external_ts_symbol_reference_rule_repo(temp.path());
        assert_written_external_symbol_rule_is_public(temp.path());

        let report = run_external_symbol_reference_check(temp.path());
        assert_no_capability_diagnostics(&report);

        let diagnostics =
            report_diagnostics_for_rule(&report, "local/ts-symbol-reference-public-sdk");
        let mut cases = diagnostic_cases(&diagnostics);
        cases.sort();
        assert_eq!(
            cases,
            [
                "ts-reference:function-call",
                "ts-reference:local-variable",
                "ts-reference:module-import",
                "ts-reference:unresolved-global",
                "ts-symbol:declaration-merge",
                "ts-symbol:function",
                "ts-symbol:local-variable",
            ],
            "{report:#?}"
        );

        let function = diagnostic_for_case(&diagnostics, "ts-symbol:function");
        assert_eq!(evidence_value(function, "symbol_name"), "answer");
        assert_eq!(evidence_value(function, "symbol_kind"), "Function");
        assert_eq!(evidence_value(function, "symbol_precision"), "ExactLocal");
        assert!(!evidence_value(function, "symbol_stable_key").is_empty());

        let merge = diagnostic_for_case(&diagnostics, "ts-symbol:declaration-merge");
        assert_eq!(evidence_value(merge, "symbol_name"), "MergeMe");
        assert_eq!(evidence_value(merge, "symbol_kind"), "Interface");
        assert_eq!(evidence_value(merge, "declaration_count"), "2");

        let call = diagnostic_for_case(&diagnostics, "ts-reference:function-call");
        assert_eq!(evidence_value(call, "reference_name"), "answer");
        assert_eq!(evidence_value(call, "reference_kind"), "Call");
        assert_eq!(evidence_value(call, "reference_status"), "Resolved");
        assert_eq!(evidence_value(call, "reference_precision"), "ExactLocal");
        assert_ne!(evidence_value(call, "reference_target"), "none");

        let import = diagnostic_for_case(&diagnostics, "ts-reference:module-import");
        assert_eq!(evidence_value(import, "reference_name"), "importedToken");
        assert_eq!(evidence_value(import, "reference_kind"), "Import");
        assert_eq!(evidence_value(import, "reference_status"), "Resolved");
        assert_eq!(
            evidence_value(import, "reference_precision"),
            "ModuleLinked"
        );
        assert_ne!(evidence_value(import, "reference_target"), "none");

        let unresolved = diagnostic_for_case(&diagnostics, "ts-reference:unresolved-global");
        assert_eq!(
            evidence_value(unresolved, "reference_name"),
            "missingGlobal"
        );
        assert_eq!(evidence_value(unresolved, "reference_status"), "Unresolved");
        assert_eq!(
            evidence_value(unresolved, "reference_precision"),
            "Unresolved"
        );
        assert_eq!(evidence_value(unresolved, "reference_target"), "none");
    }

    #[test]
    fn external_rule_consumes_go_symbols_and_references_through_public_sdk() {
        let temp = tempfile::tempdir().unwrap();
        write_external_go_symbol_reference_rule_repo(temp.path());
        assert_written_external_symbol_rule_is_public(temp.path());

        let report = run_external_symbol_reference_check(temp.path());
        assert_no_capability_diagnostics(&report);

        assert_go_symbol_reference_cases(&report);
    }

    #[test]
    fn external_rule_consumes_go_symbols_from_monorepo_submodule_without_repo_go_mod() {
        let temp = tempfile::tempdir().unwrap();
        write_external_go_symbol_reference_rule_repo(temp.path());
        write_file(
            &temp.path().join(".polint.toml"),
            r#"
[workspace]
include = ["services/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
        );
        fs::create_dir_all(temp.path().join("services/app/src")).unwrap();
        fs::rename(
            temp.path().join("go.mod"),
            temp.path().join("services/app/go.mod"),
        )
        .unwrap();
        fs::rename(
            temp.path().join("src/main.go"),
            temp.path().join("services/app/src/main.go"),
        )
        .unwrap();
        fs::remove_dir(temp.path().join("src")).unwrap();
        assert_written_external_symbol_rule_is_public(temp.path());

        let report = run_external_symbol_reference_check(temp.path());
        assert_no_capability_diagnostics(&report);

        assert_go_symbol_reference_cases(&report);
    }

    #[test]
    fn external_rule_consumes_go_symbols_from_multiple_monorepo_modules_with_one_polint_setup() {
        let temp = tempfile::tempdir().unwrap();
        write_external_go_symbol_reference_rule_repo(temp.path());
        write_file(
            &temp.path().join(".polint.toml"),
            r#"
[workspace]
include = ["services/**", "libs/**"]
exclude = []

[languages.go]
module_roots = ["services/app", "libs/shared"]
package_patterns = ["./..."]

[rules]
paths = [".polint/rules"]
"#,
        );
        write_file(
            &temp.path().join("go.work"),
            r#"go 1.24

use ./tools/only
"#,
        );
        write_file(
            &temp.path().join("tools/only/go.mod"),
            r#"module example.com/tools

go 1.24
"#,
        );
        write_file(&temp.path().join("tools/only/tool.go"), "package tool\n");
        write_file(
            &temp.path().join("libs/shared/go.mod"),
            r#"module example.com/shared

go 1.24
"#,
        );
        write_file(
            &temp.path().join("libs/shared/shared.go"),
            "package shared\n\nfunc Shared() string { return \"ok\" }\n",
        );
        fs::create_dir_all(temp.path().join("services/app/src")).unwrap();
        fs::rename(
            temp.path().join("go.mod"),
            temp.path().join("services/app/go.mod"),
        )
        .unwrap();
        fs::rename(
            temp.path().join("src/main.go"),
            temp.path().join("services/app/src/main.go"),
        )
        .unwrap();
        fs::remove_dir(temp.path().join("src")).unwrap();
        assert_written_external_symbol_rule_is_public(temp.path());

        let report = run_external_symbol_reference_check(temp.path());
        assert_no_capability_diagnostics(&report);

        assert_go_symbol_reference_cases(&report);
    }

    fn assert_go_symbol_reference_cases(report: &polint::sdk::prelude::PolintReport) {
        let diagnostics =
            report_diagnostics_for_rule(report, "local/go-symbol-reference-public-sdk");
        let mut cases = diagnostic_cases(&diagnostics);
        cases.sort();
        assert_eq!(
            cases,
            [
                "go-reference:field-selector",
                "go-reference:function-call",
                "go-reference:local-variable",
                "go-reference:method-call",
            ],
            "{report:#?}"
        );

        let function = diagnostic_for_case(&diagnostics, "go-reference:function-call");
        assert_eq!(evidence_value(function, "symbol_name"), "Build");
        assert_eq!(evidence_value(function, "symbol_kind"), "Function");
        assert_eq!(
            evidence_value(function, "symbol_precision"),
            "ExactSemantic"
        );
        assert_eq!(evidence_value(function, "reference_kind"), "Call");
        assert_eq!(evidence_value(function, "reference_status"), "Resolved");
        assert_eq!(
            evidence_value(function, "reference_precision"),
            "ExactSemantic"
        );
        assert_ne!(evidence_value(function, "reference_target"), "none");

        let method = diagnostic_for_case(&diagnostics, "go-reference:method-call");
        assert_eq!(evidence_value(method, "symbol_name"), "Label");
        assert_eq!(evidence_value(method, "symbol_kind"), "Method");
        assert_eq!(evidence_value(method, "reference_kind"), "Call");
        assert_eq!(evidence_value(method, "reference_status"), "Resolved");

        let field = diagnostic_for_case(&diagnostics, "go-reference:field-selector");
        assert_eq!(evidence_value(field, "symbol_name"), "Name");
        assert_eq!(evidence_value(field, "symbol_kind"), "Field");
        assert_eq!(evidence_value(field, "reference_kind"), "MemberAccess");
        assert_eq!(evidence_value(field, "reference_status"), "Resolved");

        let local = diagnostic_for_case(&diagnostics, "go-reference:local-variable");
        assert_eq!(evidence_value(local, "symbol_name"), "local");
        assert_eq!(evidence_value(local, "symbol_kind"), "Variable");
        assert_eq!(evidence_value(local, "reference_kind"), "Read");
        assert_eq!(evidence_value(local, "reference_status"), "Resolved");
    }

    #[test]
    fn symbol_reference_macro_mapping_and_determinism() {
        let temp = tempfile::tempdir().unwrap();
        write_external_ts_symbol_reference_rule_repo(temp.path());
        assert_written_external_symbol_rule_is_public(temp.path());

        let first = run_external_symbol_reference_check(temp.path());
        let second = run_external_symbol_reference_check(temp.path());
        let third = run_external_symbol_reference_check(temp.path());

        assert_no_capability_diagnostics(&first);
        assert_eq!(
            evidence_snapshot(&first, "local/ts-symbol-reference-public-sdk"),
            evidence_snapshot(&second, "local/ts-symbol-reference-public-sdk")
        );
        assert_eq!(
            evidence_snapshot(&second, "local/ts-symbol-reference-public-sdk"),
            evidence_snapshot(&third, "local/ts-symbol-reference-public-sdk")
        );
        assert!(
            !report_diagnostics_for_rule(&first, "local/ts-symbol-reference-public-sdk").is_empty(),
            "typed macro-derived symbol/reference rule should execute: {first:#?}"
        );
    }

    #[test]
    fn external_rule_consumes_module_relationship_facts_through_public_sdk() {
        let temp = tempfile::tempdir().unwrap();
        write_module_relationship_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let unresolved = diagnostics_for_rule(&json, "local/unresolved-import");
        assert!(
            unresolved
                .iter()
                .any(|diagnostic| diagnostic_has_evidence(diagnostic, "reason", "NotFound")),
            "expected unresolved import reason evidence: {json:#?}"
        );
        assert!(
            unresolved.iter().any(|diagnostic| diagnostic_has_evidence(
                diagnostic,
                "status",
                "Unresolved"
            )),
            "expected unresolved import status evidence: {json:#?}"
        );

        let graph = diagnostics_for_rule(&json, "local/no-ui-to-domain");
        assert!(
            graph.iter().any(|diagnostic| diagnostic_has_evidence(
                diagnostic,
                "target",
                "src/domain/model.ts"
            )),
            "expected graph diagnostic target evidence: {json:#?}"
        );
        assert!(
            diagnostics(&json)
                .iter()
                .all(|diagnostic| diagnostic["rule_id"] != "polint/capability"),
            "relationship fact views should be available through the public SDK: {json:#?}"
        );
    }

    #[test]
    fn an_import_node_and_a_bundler_load_from_different_files_names_no_one_file() {
        let temp = tempfile::tempdir().unwrap();
        write_module_relationship_rule_repo(temp.path());
        let fields =
            r#"{"name":"fields","version":"1.0.0","main":"./main.js","module":"./module.js"}"#;
        for (path, text) in [
            ("node_modules/fields/package.json", fields),
            ("node_modules/fields/main.js", "export const run = 1;\n"),
            ("node_modules/fields/module.js", "export const run = 2;\n"),
            ("src/vendored/package.json", fields),
            ("src/vendored/main.js", "export const run = 1;\n"),
            ("src/vendored/module.js", "export const run = 2;\n"),
            (
                "src/ui/package.ts",
                "import { run } from \"fields\";\nexport const packaged = run;\n",
            ),
            (
                "src/ui/vendored.ts",
                "import { run } from \"../vendored\";\nexport const vendored = run;\n",
            ),
        ] {
            write_file(&temp.path().join(path), text);
        }

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        let unresolved = diagnostics_for_rule(&json, "local/unresolved-import");
        let from = |file: &str| {
            unresolved
                .iter()
                .filter(|diagnostic| diagnostic["file"] == file)
                .collect::<Vec<_>>()
        };
        let packaged = from("src/ui/package.ts");
        assert!(
            packaged.len() == 1 && diagnostic_has_evidence(packaged[0], "reason", "ModeDependent"),
            "distinct loader targets stay open even when outside the analysed files: {json:#?}"
        );
        let vendored = from("src/ui/vendored.ts");
        assert!(
            vendored.len() == 1 && diagnostic_has_evidence(vendored[0], "reason", "ModeDependent"),
            "an analysed package whose fields name two files resolves to neither: {json:#?}"
        );
        assert!(
            diagnostic_has_evidence(
                vendored[0],
                "alternatives",
                "src/vendored/main.js,src/vendored/module.js"
            ),
            "the import lists both files a loader may run: {json:#?}"
        );
    }

    #[test]
    fn module_relationship_setup_missing_and_determinism() {
        let temp = tempfile::tempdir().unwrap();
        write_go_relationship_setup_missing_rule_repo(temp.path());

        let json = stdout_json(
            polint_cmd()
                .current_dir(temp.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );

        assert!(
            diagnostics_for_rule(&json, "local/go-relationships").is_empty(),
            "setup-missing capabilities must block the requesting local rule: {json:#?}"
        );
        assert!(
            diagnostics_for_rule(&json, "polint/capability")
                .iter()
                .any(|diagnostic| diagnostic_has_evidence(diagnostic, "status", "setup_missing")),
            "expected setup-missing capability evidence: {json:#?}"
        );

        let deterministic = tempfile::tempdir().unwrap();
        write_module_relationship_rule_repo(deterministic.path());
        let run = || {
            stdout_json(
                polint_cmd()
                    .current_dir(deterministic.path())
                    .args(["check", "--format", "json", "--fail-on", "none"])
                    .assert()
                    .success(),
            )
        };

        let first = run();
        let second = run();
        let third = run();
        let first_diagnostics = diagnostics(&first);
        let second_diagnostics = diagnostics(&second);
        let third_diagnostics = diagnostics(&third);

        assert_eq!(first_diagnostics, second_diagnostics);
        assert_eq!(second_diagnostics, third_diagnostics);
    }

    #[test]
    fn capability_change_changes_cache_entries() {
        let temp = tempfile::tempdir().unwrap();
        write_cache_capability_rule_repo(temp.path());

        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success();
        assert!(
            repo_root().join("target/polint-cli-test-rules").exists(),
            "repo-local rule host should use POLINT_RULES_TARGET_DIR when provided"
        );
        let first = cache_json_file_names(temp.path());
        assert!(!first.is_empty(), "first check should write cache files");

        let rule_path = temp.path().join(".polint/rules/src/main.rs");
        let rule_source = fs::read_to_string(&rule_path).unwrap();
        fs::write(
            &rule_path,
            rule_source
                .replace(
                    "literals: StringLiterals<'_>",
                    "module_graph: ModuleGraphFacts<'_>",
                )
                .replace("literals.iter().count()", "module_graph.nodes().len()"),
        )
        .unwrap();

        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success();
        let second = cache_json_file_names(temp.path());

        assert!(
            second.difference(&first).next().is_some(),
            "changing only requested capabilities should create new cache entries\nfirst={first:#?}\nsecond={second:#?}"
        );
    }
}

#[test]
fn check_max_diagnostics_truncates_sorted_json_in_example_repo() {
    let root = repo_root().join("examples/ts-design-tokens");
    let json = stdout_json(
        polint_cmd()
            .current_dir(&root)
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--max-diagnostics",
                "1",
            ])
            .assert()
            .success(),
    );
    assert_eq!(diagnostics(&json).len(), 1);
}

#[test]
fn check_max_diagnostics_does_not_hide_failing_diagnostics() {
    let root = repo_root().join("examples/ts-design-tokens");
    polint_cmd()
        .current_dir(&root)
        .args([
            "check",
            "--format",
            "json",
            "--fail-on",
            "error",
            "--max-diagnostics",
            "0",
        ])
        .assert()
        .failure();
}

#[test]
fn check_only_rule_filters_out_diagnostics_when_pattern_matches_nothing() {
    let root = repo_root().join("examples/ts-design-tokens");
    let json = stdout_json(
        polint_cmd()
            .current_dir(&root)
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--only-rule",
                "absent/nope",
            ])
            .assert()
            .success(),
    );
    assert!(diagnostics(&json).is_empty());
}

#[test]
fn init_new_rule_and_check_json_smoke() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(temp.path())
        .args(["new-rule", "generic", "agent-smoke"])
        .assert()
        .success();
    point_generated_rule_pack_at_local_polint(temp.path());
    polint_cmd()
        .current_dir(temp.path())
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .success();
}

#[test]
fn cookbook_golden_empty_report_fragment_is_valid_polint_json() {
    let raw = include_str!("fixtures/cookbook-empty-report-fragment.json");
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(raw).unwrap();
    assert_eq!(report.version, 1);
    assert!(report.diagnostics.is_empty());
}

#[test]
fn rules_json_stdout_should_be_parseable_json() {
    let temp = tempfile::tempdir().unwrap();
    write_phase8_raw_color_fixture(temp.path(), "error");

    let json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase8",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert_eq!(diagnostics(&json).len(), 0);
}

#[test]
fn check_fail_on_warn_error_none_exit_codes_are_stable() {
    let temp = tempfile::tempdir().unwrap();
    write_phase8_raw_color_fixture(temp.path(), "warn");

    raw_color_rule_cmd()
        .current_dir(temp.path())
        .args([
            "check",
            "--profile",
            "phase8",
            "--format",
            "json",
            "--fail-on",
            "warn",
        ])
        .assert()
        .failure()
        .code(1);

    raw_color_rule_cmd()
        .current_dir(temp.path())
        .args([
            "check",
            "--profile",
            "phase8",
            "--format",
            "json",
            "--fail-on",
            "error",
        ])
        .assert()
        .success();

    raw_color_rule_cmd()
        .current_dir(temp.path())
        .args([
            "check",
            "--profile",
            "phase8",
            "--format",
            "json",
            "--fail-on",
            "none",
        ])
        .assert()
        .success();
}

#[test]
fn fatal_config_parse_error_exits_two() {
    let temp = tempfile::tempdir().unwrap();
    write_file(&temp.path().join(".polint.toml"), "[profiles.phase8\n");

    polint_cmd()
        .current_dir(temp.path())
        .arg("check")
        .assert()
        .failure()
        .code(2);
}

#[test]
fn sarif_no_cache_and_rule_paths_are_supported() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(".polint.toml"),
        r#"
[rules]
paths = [".polint/rules", "tools/policy-rules"]

[profiles.phase2]
rules = ["local/no-raw-colors"]
"#,
    )
    .unwrap();
    fs::write(
        temp.path().join("component.tsx"),
        "export const color = \"#ff00aa\";",
    )
    .unwrap();

    let sarif = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase2",
                "--format",
                "sarif",
                "--no-cache",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert_eq!(sarif.pointer("/runs/0/tool/driver/name").unwrap(), "polint");
    assert!(sarif.pointer("/runs/0/tool/driver/rules").is_some());
    assert_eq!(
        sarif.pointer("/runs/0/results/0/ruleId").unwrap(),
        "local/no-raw-colors"
    );
}

#[test]
fn sarif_output_includes_ci_fields_and_honors_fail_threshold() {
    let temp = tempfile::tempdir().unwrap();
    write_phase8_raw_color_fixture(temp.path(), "warn");

    let sarif = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase8",
                "--format",
                "sarif",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert_eq!(sarif.pointer("/version").unwrap(), "2.1.0");
    assert_eq!(sarif.pointer("/runs/0/tool/driver/name").unwrap(), "polint");
    assert!(sarif.pointer("/runs/0/tool/driver/rules").is_some());
    assert_eq!(
        sarif.pointer("/runs/0/results/0/ruleId").unwrap(),
        "local/no-raw-colors"
    );
    assert!(
        sarif
            .pointer("/runs/0/results/0/message/text")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|message| message.contains("Raw color"))
    );
    assert!(
        sarif
            .pointer("/runs/0/results/0/fingerprints/polint~1v1")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|fingerprint| !fingerprint.is_empty())
    );
    assert_eq!(
        sarif
            .pointer("/runs/0/results/0/locations/0/physicalLocation/artifactLocation/uri")
            .unwrap(),
        "component.tsx"
    );

    raw_color_rule_cmd()
        .current_dir(temp.path())
        .args([
            "check",
            "--profile",
            "phase8",
            "--format",
            "sarif",
            "--fail-on",
            "warn",
        ])
        .assert()
        .failure()
        .code(1);
}

#[test]
fn check_no_cache_does_not_create_cache_directory() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(".polint.toml"),
        r##"
[profiles.phase7]
rules = ["local/no-raw-colors"]
"##,
    )
    .unwrap();
    fs::write(
        temp.path().join("component.tsx"),
        "export const color = \"#ff00aa\";",
    )
    .unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args([
            "check",
            "--profile",
            "phase7",
            "--format",
            "json",
            "--no-cache",
            "--fail-on",
            "none",
        ])
        .assert()
        .success();

    assert!(!temp.path().join(".polint/cache").exists());
}

#[test]
fn check_no_cache_bypasses_cache_writes() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(".polint.toml"),
        r##"
[profiles.phase7]
rules = ["local/no-raw-colors"]
"##,
    )
    .unwrap();
    fs::write(
        temp.path().join("component.tsx"),
        "export const color = \"#ff00aa\";",
    )
    .unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .args([
            "check",
            "--profile",
            "phase7",
            "--format",
            "json",
            "--no-cache",
            "--fail-on",
            "none",
        ])
        .assert()
        .success();

    assert_eq!(cache_json_count(temp.path()), 0);
}

#[test]
fn cache_status_reports_structured_cache_layout() {
    let temp = tempfile::tempdir().unwrap();
    write_file(&temp.path().join(".polint/cache/analysis/a.json"), "{}");
    write_file(
        &temp.path().join(".polint/cache/rules-target/debug/rules"),
        "bin",
    );

    let mut command = polint_cmd();
    command.env_remove("POLINT_RULES_TARGET_DIR");
    let json = stdout_json(
        command
            .current_dir(temp.path())
            .args(["cache", "status", "--format", "json"])
            .assert()
            .success(),
    );

    assert_eq!(
        json["schema"],
        "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-cache-status-v1.json"
    );
    assert!(
        path_str_ends_with(json["root"].as_str().unwrap(), ".polint/cache"),
        "unexpected cache root: {json:#?}"
    );
    let categories = json["categories"].as_array().unwrap();
    // Every directory polint writes under the cache root is reported, with the
    // role that decides how CI may cache it. A directory missing from this list
    // is a directory `polint cache clean` cannot reach and `action.yml` cannot
    // know about.
    let reported = categories
        .iter()
        .map(|category| {
            (
                category["name"].as_str().unwrap().to_string(),
                category["role"].as_str().unwrap().to_string(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reported,
        vec![
            ("analysis".to_string(), "source-validated".to_string()),
            ("layers".to_string(), "source-validated".to_string()),
            ("derived".to_string(), "source-validated".to_string()),
            ("semantic-store".to_string(), "source-validated".to_string()),
            ("rules-target".to_string(), "compiler-output".to_string()),
            (
                "extensions-target".to_string(),
                "compiler-output".to_string()
            ),
            ("review".to_string(), "scratch".to_string()),
        ],
        "unexpected cache categories: {json:#?}"
    );
    assert!(categories.iter().any(|category| {
        category["name"] == "analysis"
            && category["files"] == 1
            && category["path"]
                .as_str()
                .is_some_and(|path| path_str_ends_with(path, ".polint/cache/analysis"))
    }));
    assert!(
        categories
            .iter()
            .any(|category| { category["name"] == "rules-target" && category["files"] == 1 })
    );
    assert!(
        categories.iter().any(|category| {
            category["name"] == "layers" && category["exists"] == false && category["files"] == 0
        }),
        "cache status should report the managed layers category without requiring it to exist: {json:#?}"
    );
}

#[test]
fn cache_clean_analysis_removes_only_analysis_directory() {
    let temp = tempfile::tempdir().unwrap();
    write_file(&temp.path().join(".polint/cache/analysis/a.json"), "{}");
    write_file(&temp.path().join(".polint/cache/unmanaged.json"), "{}");
    write_file(
        &temp.path().join(".polint/cache/rules-target/debug/rules"),
        "bin",
    );

    polint_cmd()
        .current_dir(temp.path())
        .args(["cache", "clean", "--category", "analysis"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed"));

    assert!(!temp.path().join(".polint/cache/analysis").exists());
    assert!(temp.path().join(".polint/cache/unmanaged.json").exists());
    assert!(temp.path().join(".polint/cache/rules-target").exists());
}

#[test]
fn cache_prune_size_supports_dry_run_and_actual_removal() {
    let temp = tempfile::tempdir().unwrap();
    write_file(&temp.path().join(".polint/cache/derived/a.bin"), "abcdef");

    polint_cmd()
        .current_dir(temp.path())
        .args([
            "cache",
            "prune",
            "--category",
            "derived",
            "--max-size-mb",
            "0",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Would remove"));
    assert!(temp.path().join(".polint/cache/derived/a.bin").exists());

    polint_cmd()
        .current_dir(temp.path())
        .args([
            "cache",
            "prune",
            "--category",
            "derived",
            "--max-size-mb",
            "0",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed"));
    assert!(!temp.path().join(".polint/cache/derived/a.bin").exists());
}

fn write_phase7_cache_fixture(root: &Path) {
    fs::write(
        root.join(".polint.toml"),
        r##"
[profiles.phase7]
rules = ["local/no-raw-colors", "local/go-cyclomatic-complexity"]

[[rules.config]]
id = "local/no-raw-colors"
files = ["**/*.tsx"]
"##,
    )
    .unwrap();
    fs::write(
        root.join("component.tsx"),
        r##"
import { token } from "./tokens";

export function Button() {
  return <div data-color="#ff00aa">{token}</div>;
}
"##,
    )
    .unwrap();
    fs::write(
        root.join("payment.go"),
        r#"
package payment

func Authorize(user string) bool {
    return user != ""
}
"#,
    )
    .unwrap();
}

#[test]
fn check_cache_writes_fact_metadata() {
    let temp = tempfile::tempdir().unwrap();
    write_phase7_cache_fixture(temp.path());

    let _json = stdout_json(
        polint_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase7",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    assert!(cache_json_count(temp.path()) >= 2);
    let cache_bytes = fs::read(cache_json_paths(temp.path()).into_iter().next().unwrap()).unwrap();
    let cache_entry = String::from_utf8_lossy(&cache_bytes);
    assert!(!cache_entry.contains("export function Button"));
    assert!(!cache_entry.contains("package payment"));
}

#[test]
fn check_cached_output_is_deterministic_across_repeated_runs() {
    let temp = tempfile::tempdir().unwrap();
    write_phase7_cache_fixture(temp.path());
    let run = || {
        stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args([
                    "check",
                    "--profile",
                    "phase7",
                    "--format",
                    "json",
                    "--fail-on",
                    "none",
                ])
                .assert()
                .success(),
        )
    };

    let first = run();
    let second = run();
    let third = run();

    assert_eq!(second, first);
    assert_eq!(third, first);
    assert!(cache_json_count(temp.path()) >= 2);
}

#[test]
fn check_parallel_cached_output_is_deterministic_across_repeated_runs() {
    let temp = tempfile::tempdir().unwrap();
    write_phase7_cache_fixture(temp.path());
    let run = || {
        stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args([
                    "check",
                    "--profile",
                    "phase7",
                    "--format",
                    "json",
                    "--fail-on",
                    "none",
                ])
                .assert()
                .success(),
        )
    };

    let first = run();
    let second = run();
    let third = run();

    assert_eq!(second, first);
    assert_eq!(third, first);
    assert!(cache_json_count(temp.path()) >= 2);
}

#[test]
fn recorded_rule_times_change_neither_the_report_nor_other_cache_entries() {
    let temp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    write_rule_timing_repo(temp.path());
    let run = || run_rule_timing_check(temp.path(), cache.path());

    let (cold, cold_dispatch) = run();
    let timings = rule_timings_entry(cache.path());
    let (timed, timed_dispatch) = run();
    let timed_entries = cache_entries_except(cache.path(), &timings);
    fs::remove_file(&timings).unwrap();
    let (untimed, untimed_dispatch) = run();
    let untimed_entries = cache_entries_except(cache.path(), &timings);
    fs::write(&timings, "{\"schema\": \"rule-timings-v1\", \"micros\": {").unwrap();
    let (after_corrupt, after_corrupt_dispatch) = run();

    assert!(
        cold.contains("local/timing-imports") && cold.contains("local/timing-functions"),
        "fixture rules should report: {cold}"
    );
    assert_eq!(
        [
            cold_dispatch,
            timed_dispatch,
            untimed_dispatch,
            after_corrupt_dispatch
        ],
        [
            "registration",
            "longest-first",
            "registration",
            "registration"
        ],
        "only a pass with the previous pass's times starts rules longest-first"
    );
    assert_eq!(timed, cold);
    assert_eq!(untimed, cold);
    assert_eq!(after_corrupt, cold);
    assert_eq!(timed_entries, untimed_entries);
    assert_eq!(
        rule_timings_entry(cache.path()),
        timings,
        "the pass after a corrupt entry records its times again"
    );
}

/// The report, and the order the rule host said its rule pass started rules in.
fn run_rule_timing_check(root: &Path, cache_root: &Path) -> (String, &'static str) {
    let output = polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_DIR", cache_root)
        .env("RUST_LOG", "polint::rules=debug")
        .args(["check", "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run check with rule start-order logging on");
    assert!(output.status.success(), "{output:#?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let dispatch = if stderr.contains("LongestFirst") {
        "longest-first"
    } else if stderr.contains("Registration") {
        "registration"
    } else {
        "unreported"
    };
    (String::from_utf8(output.stdout).unwrap(), dispatch)
}

fn write_rule_timing_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    // Keep the embedded engine so `RUST_LOG=polint::rules=debug` emits the
    // engine's `RuleStartOrder` dispatch logs observed by this timing test.
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}" }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/timing-imports",
    description = "Reports every import.",
    severity = "warn"
)]
fn timing_imports(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    for import in imports.iter() {
        ctx.warn(&import.span, format!("imports `{}`", import.path));
    }
    Ok(())
}

#[polint::rule(
    id = "local/timing-functions",
    description = "Reports every function.",
    severity = "warn"
)]
fn timing_functions(ctx: &mut RuleCtx<'_>, functions: Functions<'_>) -> RuleResult {
    for function in functions.iter() {
        ctx.warn(&function.span, format!("declares `{}`", function.name));
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![timing_imports(), timing_functions()])
}
"#,
    );
    write_file(
        &root.join("src/main.go"),
        r#"package main

import (
	"fmt"
	"strings"
)

func main() {
	fmt.Println(shout("ok"))
}

func shout(value string) string {
	return strings.ToUpper(value)
}
"#,
    );
    write_file(
        &root.join("src/app.ts"),
        r#"import { join } from "node:path";

export function app(): string {
  return join("a", "b");
}
"#,
    );
}

/// The analysis-cache entry that holds the rules' recorded times.
fn rule_timings_entry(cache_root: &Path) -> PathBuf {
    let mut entries = fs::read_dir(cache_root.join("analysis"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            fs::read_to_string(path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .is_some_and(|entry| entry["schema"] == "rule-timings-v1")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entries.len(),
        1,
        "expected one rule timings entry: {entries:?}"
    );
    entries.remove(0)
}

/// Every cache file but `excluded`, by path relative to the cache root.
fn cache_entries_except(cache_root: &Path, excluded: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    let mut pending = vec![cache_root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path != excluded {
                let relative = path
                    .strip_prefix(cache_root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.push((relative, fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

#[test]
fn check_no_cache_bypasses_cache_reads_and_writes() {
    let temp = tempfile::tempdir().unwrap();
    write_phase7_cache_fixture(temp.path());
    let run = |no_cache: bool| {
        let mut args = vec![
            "check",
            "--profile",
            "phase7",
            "--format",
            "json",
            "--fail-on",
            "none",
        ];
        if no_cache {
            args.push("--no-cache");
        }
        stdout_string(
            polint_cmd()
                .current_dir(temp.path())
                .args(args)
                .assert()
                .success(),
        )
    };

    let cold = run(false);
    let cache_files_after_cold = cache_json_count(temp.path());
    let warm = run(false);
    let no_cache = run(true);
    let cache_files_after_no_cache = cache_json_count(temp.path());

    assert!(cache_files_after_cold >= 2);
    assert_eq!(warm, cold);
    assert_eq!(no_cache, cold);
    assert_eq!(cache_files_after_no_cache, cache_files_after_cold);
}

#[test]
fn discovery_detects_all_supported_extensions() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[profiles.phase2]
rules = ["local/no-raw-colors"]

[[rules.config]]
id = "local/no-raw-colors"
severity = "error"
files = ["**/*.ts", "**/*.tsx", "**/*.js", "**/*.jsx"]
"#,
    )
    .unwrap();
    for path in ["src/a.ts", "src/b.tsx", "src/c.js", "src/d.jsx"] {
        write_file(&temp.path().join(path), "export const color = \"#ff00aa\";");
    }
    write_file(
        &temp.path().join("src/main.go"),
        "package main\nfunc main() {}\n",
    );

    let json = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase2",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let files = diagnostic_files(&json, "local/no-raw-colors");
    assert!(files.contains(&"src/a.ts".to_string()));
    assert!(files.contains(&"src/b.tsx".to_string()));
    assert!(files.contains(&"src/c.js".to_string()));
    assert!(files.contains(&"src/d.jsx".to_string()));
    assert!(!files.contains(&"src/main.go".to_string()));
}

#[test]
fn discovery_respects_gitignore_include_exclude_and_supported_extensions() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(".gitignore"), "ignored.tsx\n").unwrap();
    fs::write(
        temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = ["src/excluded.tsx"]

[profiles.phase2]
rules = ["local/no-raw-colors"]
"#,
    )
    .unwrap();
    write_file(
        &temp.path().join("src/included.tsx"),
        "export const color = \"#ff00aa\";",
    );
    write_file(
        &temp.path().join("src/excluded.tsx"),
        "export const color = \"#ff00aa\";",
    );
    write_file(
        &temp.path().join("ignored.tsx"),
        "export const color = \"#ff00aa\";",
    );
    write_file(
        &temp.path().join("src/ignored.tsx"),
        "export const color = \"#ff00aa\";",
    );
    write_file(&temp.path().join("src/notes.txt"), "#ff00aa\n");

    let json = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args([
                "check",
                "--profile",
                "phase2",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );

    let files = diagnostic_files(&json, "local/no-raw-colors");
    assert!(files.contains(&"src/included.tsx".to_string()));
    assert!(!files.contains(&"src/excluded.tsx".to_string()));
    assert!(!files.contains(&"ignored.tsx".to_string()));
    assert!(!files.contains(&"src/ignored.tsx".to_string()));
    assert!(!files.contains(&"src/notes.txt".to_string()));
}

#[test]
fn discovery_respects_default_excludes() {
    let temp = tempfile::tempdir().unwrap();
    for path in [
        "src/included.tsx",
        "vendor/vendor.tsx",
        "node_modules/pkg/index.tsx",
        "target/generated.tsx",
        "src/generated.pb.go",
    ] {
        write_file(&temp.path().join(path), "export const color = \"#ff00aa\";");
    }

    let json = stdout_json(
        raw_color_rule_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );

    let files = diagnostic_files(&json, "local/no-raw-colors");
    assert!(files.contains(&"src/included.tsx".to_string()));
    assert!(!files.contains(&"vendor/vendor.tsx".to_string()));
    assert!(!files.contains(&"node_modules/pkg/index.tsx".to_string()));
    assert!(!files.contains(&"target/generated.tsx".to_string()));
    assert!(!files.contains(&"src/generated.pb.go".to_string()));
}

#[test]
fn check_json_output_is_deterministic_across_repeated_runs() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(".gitignore"), "src/ignored.ts\n").unwrap();
    fs::write(
        temp.path().join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = ["src/excluded.ts"]

[profiles.phase3]
rules = ["local/no-raw-colors"]
"#,
    )
    .unwrap();
    write_file(
        &temp.path().join("src/z.tsx"),
        "export function Button() { return <div style={{ color: \"#ffffff\" }} />; }",
    );
    write_file(
        &temp.path().join("src/excluded.ts"),
        "export const excluded = \"#333333\";",
    );
    write_file(
        &temp.path().join("src/ignored.ts"),
        "export const ignored = \"#444444\";",
    );
    write_file(
        &temp.path().join("src/a.ts"),
        "export const accent = \"#111111\";",
    );

    let first = phase3_check_json(temp.path());
    let second = phase3_check_json(temp.path());
    let third = phase3_check_json(temp.path());

    assert_eq!(second, first);
    assert_eq!(third, first);
    assert_eq!(
        diagnostic_files(&first, "local/no-raw-colors"),
        ["src/a.ts", "src/z.tsx"]
    );
}

#[test]
fn check_clean_repo_succeeds() {
    let temp = tempfile::tempdir().unwrap();
    polint_cmd()
        .current_dir(temp.path())
        .arg("init")
        .assert()
        .success();
    fs::write(
        temp.path().join("component.tsx"),
        "export const label = \"ok\";",
    )
    .unwrap();

    polint_cmd()
        .current_dir(temp.path())
        .arg("check")
        .assert()
        .success()
        .stdout(predicate::str::contains("No diagnostics"));
}

fn phase3_check_json(root: &Path) -> serde_json::Value {
    stdout_json(
        raw_color_rule_cmd()
            .current_dir(root)
            .args([
                "check",
                "--profile",
                "phase3",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    )
}

// Direct summary internals stay private.

#[test]
fn direct_summaries_internals_stay_private() {
    let temp = tempfile::tempdir().unwrap();
    write_direct_summaries_public_rule_repo(temp.path());

    let check_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let report: polint::sdk::prelude::PolintReport = serde_json::from_str(&check_json)
        .unwrap_or_else(|error| panic!("stdout was not public check JSON: {error}\n{check_json}"));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.rule_id == "local/direct-summaries-public-probe"),
        "external direct-summaries public-boundary rule should run: {report:#?}"
    );

    let inspect_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    let inspect: serde_json::Value = serde_json::from_str(&inspect_json)
        .unwrap_or_else(|error| panic!("stdout was not inspect JSON: {error}\n{inspect_json}"));
    assert_eq!(
        inspect["rules"][0]["rule_id"],
        "local/direct-summaries-public-probe"
    );
    let fact_views = inspect["rules"][0]["fact_views"]
        .as_array()
        .unwrap_or_else(|| panic!("fact_views should be an array: {inspect:#?}"));
    for canonical_path in [
        "polint::sdk::facts::ComplexityMetrics<'_>",
        "polint::sdk::facts::FileMetrics<'_>",
        "polint::sdk::facts::FunctionMetrics<'_>",
        "polint::sdk::facts::ModuleGraphFacts<'_>",
        "polint::sdk::facts::References<'_>",
        "polint::sdk::facts::ResolvedImports<'_>",
        "polint::sdk::facts::Symbols<'_>",
    ] {
        assert!(
            fact_views
                .iter()
                .any(|view| view["canonical_path"] == canonical_path),
            "inspect JSON should include public fact view {canonical_path}: {inspect_json}"
        );
    }

    let test_json = stdout_string(
        polint_cmd()
            .current_dir(temp.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let test_report: serde_json::Value = serde_json::from_str(&test_json)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{test_json}"));
    assert_eq!(test_report["summary"]["failed"], 0);

    for output in [&check_json, &inspect_json, &test_json] {
        assert_direct_summaries_public_output_is_private(output);
    }
    assert_direct_summaries_public_surfaces_are_private();
    assert_direct_summaries_cli_help_is_private();
    assert!(!repo_root().join("docs/facts/summaries.md").exists());
    assert!(!repo_root().join("docs/facts/effects.md").exists());
    assert!(!repo_root().join("docs/facts/direct-summaries.md").exists());

    let source = fs::read_to_string(temp.path().join(".polint/rules/src/main.rs")).unwrap();
    assert!(source.contains("use polint::sdk::prelude::*;"));
    assert!(source.contains("ResolvedImports<'_>"));
    assert!(source.contains("ModuleGraphFacts<'_>"));
    assert!(source.contains("Symbols<'_>"));
    assert!(source.contains("References<'_>"));
    assert!(source.contains("FileMetrics<'_>"));
    assert!(source.contains("FunctionMetrics<'_>"));
    assert!(source.contains("ComplexityMetrics<'_>"));
    assert!(source.contains("polint::runner::run_cli"));
    assert_direct_summaries_public_rule_source(&source);
}

fn assert_direct_summaries_public_output_is_private(output: &str) {
    for marker in DIRECT_SUMMARIES_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !output.contains(marker),
            "public output must not leak direct-summary internal marker `{marker}`:\n{output}"
        );
    }
}

fn assert_direct_summaries_public_surfaces_are_private() {
    let root = repo_root();
    let lib_rs = fs::read_to_string(root.join("crates/polint/src/lib.rs")).unwrap();
    let public_lib_rs = lib_rs
        .split("pub(crate) mod analysis;")
        .next()
        .unwrap_or(&lib_rs);
    let mut public_surface = public_lib_rs.to_string();
    for path in [
        root.join("README.md"),
        root.join("docs/facts"),
        root.join("crates/polint/src/sdk"),
        root.join("crates/polint/src/runner"),
        root.join("crates/polint/src/cli"),
    ] {
        public_surface.push_str(&public_surface_text(&path));
    }

    for marker in DIRECT_SUMMARIES_INTERNAL_PUBLIC_MARKERS {
        assert!(
            !public_surface.contains(marker),
            "public README/docs/facts/CLI/SDK/runner/crate-root source must not expose direct-summary marker `{marker}`"
        );
    }
}

fn assert_direct_summaries_cli_help_is_private() {
    let help_outputs = public_rule_help_outputs();

    for help in help_outputs {
        for marker in DIRECT_SUMMARIES_INTERNAL_PUBLIC_MARKERS {
            assert!(
                !help.contains(marker),
                "public CLI help must not expose direct-summary marker `{marker}`:\n{help}"
            );
        }
    }
}

const DIRECT_SUMMARIES_INTERNAL_PUBLIC_MARKERS: &[&str] = &[
    "polint.direct_summaries",
    "direct-summaries-facts",
    "summary_control",
    "summary_call",
    "summary_memory",
    "summary_tito",
    "SummaryDomain",
    "SummaryStore",
    "SummaryBuilder",
    "SummaryOutput",
    "SummaryKey",
    "ControlEffects",
    "CallEffects",
    "MemoryEffects",
    "DataFlowTito",
    "control_effects",
    "memory_effects",
    "data_flow_tito",
    "analysis::summaries",
    "Effects<'_>",
    "TaintFlows<'_>",
];

fn write_direct_summaries_public_rule_repo(root: &Path) {
    assert_direct_summaries_public_rule_source(DIRECT_SUMMARIES_PUBLIC_RULE_SOURCE);
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**", "web/src/**"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        DIRECT_SUMMARIES_PUBLIC_RULE_SOURCE,
    );
    write_direct_summaries_public_fixture_files(root);

    let case_root = root.join(".polint/tests/rules/direct_summaries_public/basic");
    write_file(
        &case_root.join("polint-test.toml"),
        r#"
rule = "local/direct-summaries-public-probe"
paths = ["src/**", "web/src/**"]

[[expect.diagnostic]]
rule_id = "local/direct-summaries-public-probe"
file = "<workspace>"
severity = "warn"
message_contains = "public facts remain compatible while direct summaries stay private"
"#,
    );
    write_direct_summaries_public_fixture_files(&case_root);
}

const DIRECT_SUMMARIES_PUBLIC_RULE_SOURCE: &str = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/direct-summaries-public-probe",
    description = "Reads supported public facts while direct summary facts stay private.",
    severity = "warn"
)]
fn direct_summaries_public_probe(
    ctx: &mut RuleCtx<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
    symbols: Symbols<'_>,
    references: References<'_>,
    file_metrics: FileMetrics<'_>,
    function_metrics: FunctionMetrics<'_>,
    complexity_metrics: ComplexityMetrics<'_>,
) -> RuleResult {
    let resolved_count = resolved.iter().count();
    let edge_count = graph.edges().len();
    let symbol_count = symbols.iter().count();
    let reference_count = references.iter().count();
    let file_metric_count = file_metrics.iter().count();
    let function_metric_count = function_metrics.iter().count();
    let complexity_metric_count = complexity_metrics.iter().count();
    let public_fact_count = resolved_count
        + edge_count
        + symbol_count
        + reference_count
        + file_metric_count
        + function_metric_count
        + complexity_metric_count;
    if public_fact_count == 0 {
        return Ok(());
    }

    ctx.report(
        Diagnostic::warning(
            ctx.rule_id(),
            "<workspace>",
            DiagnosticRange::point(1, 1),
            "public facts remain compatible while direct summaries stay private",
        )
        .with_evidence("resolved_imports", resolved_count.to_string())
        .with_evidence("module_edges", edge_count.to_string())
        .with_evidence("symbols", symbol_count.to_string())
        .with_evidence("references", reference_count.to_string())
        .with_evidence("file_metrics", file_metric_count.to_string())
        .with_evidence("function_metrics", function_metric_count.to_string())
        .with_evidence("complexity_metrics", complexity_metric_count.to_string()),
    );
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![direct_summaries_public_probe()])
}
"#;

fn assert_direct_summaries_public_rule_source(source: &str) {
    assert!(
        source.contains("use polint::sdk::prelude::*;"),
        "external rule must import the public SDK prelude only:\n{source}"
    );
    assert!(
        source.contains("ResolvedImports<'_>")
            && source.contains("ModuleGraphFacts<'_>")
            && source.contains("Symbols<'_>")
            && source.contains("References<'_>")
            && source.contains("FileMetrics<'_>")
            && source.contains("FunctionMetrics<'_>")
            && source.contains("ComplexityMetrics<'_>"),
        "external rule must request supported public fact views through its signature:\n{source}"
    );
    for forbidden in [
        concat!("polint::", "analysis"),
        concat!("polint::", "analysis_kernel"),
        concat!("polint::", "core"),
        concat!("polint::", "graph"),
        concat!("polint::", "go"),
        concat!("polint::", "ts"),
        "Capabilities::new(",
        "impl Rule for",
    ] {
        assert!(
            !source.contains(forbidden),
            "external rule source must not depend on internal API `{forbidden}`:\n{source}"
        );
    }
    assert_direct_summaries_public_output_is_private(source);
}

fn write_direct_summaries_public_fixture_files(root: &Path) {
    write_file(
        &root.join("go.mod"),
        r#"module example.com/directsummariespublic

go 1.22
"#,
    );
    write_file(
        &root.join("src/service/service.go"),
        r#"package service

import "fmt"

func FormatUser(name string) string {
	if name == "" {
		return fmt.Sprint("anonymous")
	}
	return name
}
"#,
    );
    write_file(
        &root.join("web/package.json"),
        r#"{"name":"direct-summaries-public-fixture","private":true,"type":"module"}"#,
    );
    write_file(
        &root.join("web/src/lib.ts"),
        r#"export function helper(input: string) {
  return input.trim();
}
"#,
    );
    write_file(
        &root.join("web/src/app.ts"),
        r#"import { helper } from "./lib";

export function render(name: string) {
  return helper(name);
}
"#,
    );
}

// ---------------------------------------------------------------------------
// `polint review` (review-kind rules, diff-gated).
// ---------------------------------------------------------------------------

fn review_git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn review_run_git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn review_git_init_identity(dir: &Path) {
    review_run_git(dir, &["init", "--quiet"]);
    review_run_git(dir, &["config", "user.email", "t@example.com"]);
    review_run_git(dir, &["config", "user.name", "Test"]);
    review_run_git(dir, &["config", "commit.gpgsign", "false"]);
}

fn review_git_commit_all(dir: &Path, message: &str) -> String {
    review_run_git(dir, &["add", "-A"]);
    review_run_git(dir, &["commit", "--quiet", "-m", message]);
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git rev-parse");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Write a repo-local review rule pack with one `kind = "review"` rule that
/// fires for any changed path under `db/migrations/**`.
fn write_review_rule_repo(root: &Path) {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["**/*.go", "db/**/*.sql"]
exclude = []

[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "review/migrations",
    description = "Migrations changed — a DB owner must review.",
    severity = "warn",
    kind = "review"
)]
fn migrations(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for changed in changes.iter() {
        if changed.matches_glob("db/migrations/**") {
            let line = changed.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                changed.path().to_string(),
                DiagnosticRange::point(line, 1),
                "Migration changed: a DB owner must review.",
            ));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![migrations()])
}
"#,
    );
}

fn write_fixed_line_review_rule_repo(root: &Path) {
    fs::create_dir_all(root.join(".polint/rules/src")).unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        "[workspace]\ninclude = [\"**/*.go\", \"db/migrations/**/*.sql\"]\n",
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "review/migrations",
    description = "Migrations changed — a DB owner must review.",
    severity = "warn",
    kind = "review"
)]
fn migrations(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for changed in changes.iter() {
        if changed.matches_glob("db/migrations/**") {
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                changed.path().to_string(),
                DiagnosticRange::point(1, 1),
                "Migration changed: a DB owner must review.",
            ));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![migrations()])
}
"#,
    );
}

fn write_ts_review_rule_repo(root: &Path) {
    fs::create_dir_all(root.join(".polint/rules/src")).unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        "[workspace]\ninclude = [\"src/**/*.ts\"]\n",
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "review/changed-ts",
    description = "Changed TypeScript file requires review.",
    severity = "warn",
    kind = "review"
)]
fn changed_ts(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for changed in changes.iter() {
        if changed.matches_glob("src/**/*.ts") {
            let line = changed.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                changed.path().to_string(),
                DiagnosticRange::point(line, 1),
                "Changed TypeScript file requires review.",
            ));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![changed_ts()])
}
"#,
    );
}

fn write_gorm_review_rule_repo(root: &Path) {
    fs::create_dir_all(root.join(".polint/rules/src")).unwrap();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    write_file(
        &root.join(".polint.toml"),
        "[workspace]\ninclude = [\"internal/**/models/**/*.go\"]\n",
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        &format!(
            r#"[package]
name = "polint-local-rules"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#,
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "review/gorm-model-read-indexes",
    description = "GORM model changes require read-index validation.",
    severity = "error",
    kind = "review"
)]
fn gorm_model_read_indexes(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for changed in changes.iter() {
        let is_gorm_model =
            changed.path().ends_with(".go") && changed.matches_glob("internal/**/models/**");
        if changed.is_deleted() || !is_gorm_model {
            continue;
        }
        let line = changed.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
        ctx.report(
            Diagnostic::error(
                rule_id.clone(),
                changed.path().to_string(),
                DiagnosticRange::point(line, 1),
                "GORM model changed: validate the correct read indexes for this model.",
            )
            .with_help(
                "Check the read paths for this model and add or update composite indexes in \
                 GORM tags or migrations. If no index is needed, explain why in the PR.",
            ),
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![gorm_model_read_indexes()])
}
"#,
    );
}

#[test]
fn review_fires_on_changed_path_and_is_diff_gated() {
    if !review_git_available() {
        eprintln!("skipping `polint review` test; `git` not on PATH");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_review_rule_repo(root);
    review_git_init_identity(root);

    // Base commit: a Go source and a migration.
    write_file(&root.join("app.go"), "package app\n\nfunc main() {}\n");
    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (id INT);\n",
    );
    let base = review_git_commit_all(root, "base");

    // Change the migration (watched) — the review rule should fire.
    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (id INT, name TEXT);\n",
    );
    review_git_commit_all(root, "change migration");

    let report = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["review", &base, "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let files = diagnostic_files(&report, "review/migrations");
    assert_eq!(
        files,
        vec!["db/migrations/0001_init.sql".to_string()],
        "review should fire for the changed migration: {report:#?}"
    );

    // `polint check` must NOT run the review rule (kind filter).
    let check_report = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        diagnostics_for_rule(&check_report, "review/migrations").is_empty(),
        "polint check must not emit review-kind diagnostics: {check_report:#?}"
    );
}

#[test]
fn review_line_gate_keeps_watched_path_when_change_is_below_line_one() {
    if !review_git_available() {
        eprintln!("skipping `polint review` test; `git` not on PATH");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_review_rule_repo(root);
    review_git_init_identity(root);

    write_file(&root.join("app.go"), "package app\n\nfunc main() {}\n");
    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (\n    id INT\n);\n",
    );
    let base = review_git_commit_all(root, "base");

    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (\n    id BIGINT\n);\n",
    );
    review_git_commit_all(root, "change migration below first line");

    let report = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["review", &base, "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let diagnostics = diagnostics_for_rule(&report, "review/migrations");
    assert_eq!(
        diagnostics.len(),
        1,
        "line-aware review gate should keep a changed-line anchored path watcher: {report:#?}"
    );
    assert_eq!(
        diagnostics[0]["range"]["start_line"], 2,
        "path watcher should anchor on the first changed line: {report:#?}"
    );
}

#[test]
fn review_diff_gate_drops_off_diff_findings_unless_opted_out() {
    if !review_git_available() {
        eprintln!("skipping `polint review` test; `git` not on PATH");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_review_rule_repo(root);
    review_git_init_identity(root);

    write_file(&root.join("app.go"), "package app\n\nfunc main() {}\n");
    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (id INT);\n",
    );
    let base = review_git_commit_all(root, "base");

    // Change ONLY app.go — the migration is unchanged, so the rule's finding on
    // db/migrations/** is off-diff and must be gated out by default.
    write_file(
        &root.join("app.go"),
        "package app\n\nfunc main() { _ = 1; }\n",
    );
    review_git_commit_all(root, "change unrelated file");

    // Default diff gate: the off-diff migration finding is dropped.
    let gated = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["review", &base, "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        diagnostics_for_rule(&gated, "review/migrations").is_empty(),
        "default diff gate should drop the off-diff finding: {gated:#?}"
    );

    // Now change the migration too and confirm `--no-diff-gate` surfaces it.
    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (id INT, extra TEXT);\n",
    );
    review_git_commit_all(root, "change migration too");
    let ungated = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args([
                "review",
                &base,
                "--no-diff-gate",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostic_files(&ungated, "review/migrations"),
        vec!["db/migrations/0001_init.sql".to_string()],
        "with --no-diff-gate the review finding is surfaced: {ungated:#?}"
    );
}

#[test]
fn review_whole_file_keeps_fixed_line_finding_on_changed_file() {
    if !review_git_available() {
        eprintln!("skipping `polint review` test; `git` not on PATH");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_fixed_line_review_rule_repo(root);
    review_git_init_identity(root);

    write_file(&root.join("app.go"), "package app\n\nfunc main() {}\n");
    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (\n    id INT\n);\n",
    );
    let base = review_git_commit_all(root, "base");

    write_file(
        &root.join("db/migrations/0001_init.sql"),
        "CREATE TABLE t (\n    id BIGINT\n);\n",
    );
    review_git_commit_all(root, "change migration below first line");

    let line_gated = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["review", &base, "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        diagnostics_for_rule(&line_gated, "review/migrations").is_empty(),
        "default line-aware gate should drop a fixed line-1 finding: {line_gated:#?}"
    );

    let whole_file = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args([
                "review",
                &base,
                "--whole-file",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostic_files(&whole_file, "review/migrations"),
        vec!["db/migrations/0001_init.sql".to_string()],
        "--whole-file should keep findings on changed files regardless of line range: {whole_file:#?}"
    );
}

#[test]
fn review_honors_comment_ignores_by_default() {
    if !review_git_available() {
        eprintln!("skipping `polint review` test; `git` not on PATH");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_ts_review_rule_repo(root);
    review_git_init_identity(root);

    write_file(
        &root.join("src/component.ts"),
        r#"// polint-ignore-next-line review/changed-ts -- reviewed separately
export const value = "old";
"#,
    );
    let base = review_git_commit_all(root, "base");

    write_file(
        &root.join("src/component.ts"),
        r#"// polint-ignore-next-line review/changed-ts -- reviewed separately
export const value = "new";
"#,
    );
    review_git_commit_all(root, "change ignored line");

    let report = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["review", &base, "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        diagnostics_for_rule(&report, "review/changed-ts").is_empty(),
        "review should honor comment ignores by default: {report:#?}"
    );
}

#[test]
fn review_gorm_model_example_requires_read_index_validation() {
    if !review_git_available() {
        eprintln!("skipping `polint review` test; `git` not on PATH");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_gorm_review_rule_repo(root);
    review_git_init_identity(root);

    write_file(
        &root.join("internal/billing/models/invoice.go"),
        r#"package models

import "time"

type Invoice struct {
	ID        string
	AccountID string
	Status    string
	CreatedAt time.Time
}
"#,
    );
    write_file(
        &root.join("internal/billing/service.go"),
        "package billing\n\nfunc Service() {}\n",
    );
    let base = review_git_commit_all(root, "base");

    write_file(
        &root.join("internal/billing/models/invoice.go"),
        r#"package models

import "time"

type Invoice struct {
	ID        string
	AccountID string `gorm:"index:idx_invoices_account_status_created_at,priority:1"`
	Status    string `gorm:"index:idx_invoices_account_status_created_at,priority:2"`
	CreatedAt time.Time `gorm:"index:idx_invoices_account_status_created_at,priority:3"`
}
"#,
    );
    review_git_commit_all(root, "add invoice read index");

    let report = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["review", &base, "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let diagnostics = diagnostics_for_rule(&report, "review/gorm-model-read-indexes");
    assert_eq!(
        diagnostics.len(),
        1,
        "changed GORM model should require read-index validation: {report:#?}"
    );
    assert_eq!(
        diagnostics[0]["file"], "internal/billing/models/invoice.go",
        "diagnostic should point at the changed GORM model: {report:#?}"
    );
    assert_eq!(
        diagnostics[0]["range"]["start_line"], 7,
        "diagnostic should anchor on the first changed model line: {report:#?}"
    );
}

#[test]
fn review_requires_local_rule_hosts() {
    if !review_git_available() {
        eprintln!("skipping `polint review` test; `git` not on PATH");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write_file(
        &root.join(".polint.toml"),
        "[workspace]\ninclude = [\"**/*.txt\"]\n",
    );
    review_git_init_identity(root);
    write_file(&root.join("a.txt"), "x\n");
    review_git_commit_all(root, "base");

    polint_cmd()
        .current_dir(root)
        .args(["review", "HEAD"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("requires repo-local rules"))
        .stderr(predicate::str::contains(
            "polint new-rule generic <name> --review",
        ));
}

#[cfg(not(feature = "lang-go"))]
#[test]
fn disabled_go_feature_reports_capability_diagnostic() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        &dir.path().join("main.go"),
        "package main\nfunc main() {}\n",
    );

    let report = stdout_json(
        polint_cmd()
            .current_dir(dir.path())
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ])
            .assert()
            .success(),
    );
    let diagnostic = diagnostics_for_rule(&report, "polint/capability")
        .into_iter()
        .find(|diagnostic| diagnostic_has_evidence(diagnostic, "feature", "lang-go"))
        .expect("disabled Go frontend should emit a capability diagnostic");
    assert_eq!(diagnostic["file"], "main.go");
    assert!(diagnostic_has_evidence(
        diagnostic,
        "reason",
        "language-feature-disabled"
    ));
    assert!(diagnostic_has_evidence(diagnostic, "status", "unsupported"));
}

#[cfg(not(feature = "lang-typescript"))]
#[test]
fn disabled_typescript_feature_reports_capability_diagnostic() {
    let dir = tempfile::tempdir().unwrap();
    write_file(&dir.path().join("main.ts"), "export const value = 1;\n");

    let report = stdout_json(
        polint_cmd()
            .current_dir(dir.path())
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ])
            .assert()
            .success(),
    );
    let diagnostic = diagnostics_for_rule(&report, "polint/capability")
        .into_iter()
        .find(|diagnostic| diagnostic_has_evidence(diagnostic, "feature", "lang-typescript"))
        .expect("disabled TypeScript frontend should emit a capability diagnostic");
    assert_eq!(diagnostic["file"], "main.ts");
    assert!(diagnostic_has_evidence(
        diagnostic,
        "reason",
        "language-feature-disabled"
    ));
    assert!(diagnostic_has_evidence(diagnostic, "status", "unsupported"));
}

#[cfg(feature = "lang-go")]
#[test]
fn enabled_go_feature_does_not_report_feature_disabled() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        &dir.path().join("main.go"),
        "package main\nfunc main() {}\n",
    );
    let report = stdout_json(
        polint_cmd()
            .current_dir(dir.path())
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ])
            .assert()
            .success(),
    );
    assert!(
        diagnostics_for_rule(&report, "polint/capability")
            .iter()
            .all(|diagnostic| { !diagnostic_has_evidence(diagnostic, "feature", "lang-go") })
    );
}

#[cfg(feature = "lang-typescript")]
#[test]
fn enabled_typescript_feature_does_not_report_feature_disabled() {
    let dir = tempfile::tempdir().unwrap();
    write_file(&dir.path().join("main.ts"), "export const value = 1;\n");
    let report = stdout_json(
        polint_cmd()
            .current_dir(dir.path())
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ])
            .assert()
            .success(),
    );
    assert!(
        diagnostics_for_rule(&report, "polint/capability")
            .iter()
            .all(|diagnostic| {
                !diagnostic_has_evidence(diagnostic, "feature", "lang-typescript")
            })
    );
}

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
#[test]
fn thin_sdk_rule_pack_matches_embedded_engine_byte_for_byte() {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");
    // Reuse compiled dependencies across runs in the shared rules target
    // directory while isolating and clearing each parity fixture's own root
    // binaries, helpers, and fingerprints before and after execution.
    let target_dir = shared_rules_target_dir();

    // Each pack also carries what a thin host must handle like an embedded
    // one: a helper binary next to the host named by `default-run`, a rule that
    // reads standard input before its first engine query, and (on Unix) a
    // source file whose name is not UTF-8. The thin pack also builds
    // `serde_json` with a feature the engine does not, so the structured
    // evidence crossing between them must not depend on either build's
    // features.
    let run_pack = |features_clause: &str,
                    pkg_suffix: &str|
     -> (
        String,
        String,
        tempfile::TempDir,
        PathBuf,
        RuleHostRootArtifactGuard,
    ) {
        let extra_dependencies = if pkg_suffix == "thin" {
            "serde_json = { version = \"1\", features = [\"arbitrary_precision\"] }\n"
        } else {
            ""
        };
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join(".polint/rules/Cargo.toml");
        let suffix = rule_pack_suffix(&manifest_path);
        let pkg_name = format!("polint-thin-sdk-test-{pkg_suffix}-{suffix}");
        let helper_name = format!("{pkg_name}-helper");
        let root_guard = RuleHostRootArtifactGuard::new(
            target_dir.clone(),
            pkg_name.clone(),
            vec![helper_name.clone()],
        );
        let host = target_dir
            .join("debug")
            .join(format!("{pkg_name}{}", std::env::consts::EXE_SUFFIX));
        assert!(
            !host.exists(),
            "stale parity host binary must be removed before building: {}",
            host.display()
        );
        write_file(
            &dir.path().join(".polint.toml"),
            r#"
[workspace]
include = ["**/*.ts"]

[[rules.config]]
id = "local/thin-import-and-guard"
severity = "error"
banned_prefix = "legacy/"
review_after = 2026-03-01T04:05:06Z
limit = 3
ratio = 0.5
strict = true
names = ["a", "b"]
nested = { key = "value", deep = { n = 1 } }
"#,
        );
        write_file(
            &dir.path().join("src/service.ts"),
            r#"
import { oldHelper } from "legacy/helper";

function authorize() {}
function writeLedger() { oldHelper(); }

export function allowed() {
  authorize();
  writeLedger();
}

export function missingGuard() {
  writeLedger();
}
"#,
        );
        write_file(
            &manifest_path,
            &format!(
                r#"[package]
name = "{pkg_name}"
version = "0.1.0"
edition = "2024"
publish = false
default-run = "{pkg_name}"

[dependencies]
polint = {{ path = "{polint_path}"{features_clause} }}
rayon = "1"
{extra_dependencies}
[workspace]
"#
            ),
        );
        write_file(
            &dir.path()
                .join(".polint/rules/src/bin")
                .join(format!("{helper_name}.rs")),
            "fn main() {}\n",
        );
        // Only `cargo run` applies a cargo `[env]` table, so the host must be
        // started through cargo for the rule below to see it. A value the table
        // forces wins over one polint sets for the host.
        write_file(
            &dir.path().join(".cargo/config.toml"),
            "[env]\nPOLINT_TEST_CARGO_ENV = \"from-cargo-config\"\n\
             POLINT_TEST_CARGO_FORCES_JOBS = \"3\"\n\
             POLINT_JOBS = { value = \"3\", force = true }\n",
        );
        // A runner that closes every descriptor it did not open before it
        // starts the host, as wrapper scripts commonly do.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let runner = dir.path().join("close-fds-runner");
            write_file(
                &runner,
                "#!/bin/sh\nfor fd in 3 4 5 6 7 8 9; do eval \"exec $fd>&-\"; done\nexec \"$@\"\n",
            );
            std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
            let config = dir.path().join(".cargo/config.toml");
            let text = std::fs::read_to_string(&config).unwrap();
            write_file(
                &config,
                &format!(
                    "{text}\n[target.'cfg(unix)']\nrunner = \"{}\"\n",
                    runner.display()
                ),
            );
        }
        // Linux file systems store names as bytes; macOS and Windows reject a
        // name that is not valid Unicode.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            write_file(
                &dir.path()
                    .join("src")
                    .join(std::ffi::OsStr::from_bytes(b"caf\xff.ts")),
                "import { other } from \"legacy/other\";\nexport const value = other;\n",
            );
        }
        write_file(
            &dir.path().join(".polint/rules/src/main.rs"),
            r#"
use std::process::ExitCode;
use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/thin-import-and-guard",
    description = "Verify snapshot views, custom settings, and RPC policy queries",
    severity = "warn"
)]
fn thin_import_and_guard(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    imports: Imports<'_>,
    call_graph: CallGraph<'_>,
    control_flow: ControlFlow<'_>,
) -> RuleResult {
    if std::env::var_os("POLINT_TEST_RULE_EXITS_EARLY").is_some() {
        std::process::exit(0);
    }
    if std::env::var_os("POLINT_TEST_RULE_PRINTS").is_some() {
        println!("debug output from a rule");
    }
    let mut byte = [0_u8; 1];
    let _ = std::io::Read::read(&mut std::io::stdin(), &mut byte);
    let mut problems = Vec::new();
    if std::env::var("POLINT_TEST_CARGO_ENV").as_deref() != Ok("from-cargo-config") {
        problems.push("the cargo [env] table did not reach the rule host");
    }
    if let Ok(forced) = std::env::var("POLINT_TEST_CARGO_FORCES_JOBS") {
        if std::env::var("POLINT_JOBS").as_deref() != Ok(forced.as_str()) {
            problems.push("a value the cargo [env] table forces did not reach the rule host");
        }
        if rayon::current_num_threads().to_string() != forced {
            problems.push("the forced job count does not size the rule host's workers");
        }
    }
    #[cfg(unix)]
    {
        let inherited = std::process::Command::new("cat").status();
        if !inherited.is_ok_and(|status| status.success()) {
            problems.push("a process inheriting standard input failed");
        }
    }
    let prefix = ctx
        .options()
        .settings
        .get("banned_prefix")
        .and_then(|value| value.as_str())
        .unwrap_or("legacy/")
        .to_string();
    if let Some((_, first)) = imports.edges().next() {
        for problem in problems {
            ctx.warn(&first.span, problem);
        }
        // Every setting as the rule reads it, so the thin and embedded reports
        // compare the values themselves.
        let settings = format!("settings {:?}", ctx.options().settings);
        ctx.warn(&first.span, settings);
    }
    for (file, import) in imports.edges() {
        if import.path.starts_with(&prefix) && files.get(file.id).is_some() {
            ctx.warn(&import.span, format!("forbidden import `{}`", import.path));
        }
    }
    let _edge_count = call_graph.edges().count();
    let query = GuardQuery::new(
        EventPattern::call("writeLedger"),
        GuardPattern::call_any(["authorize"]),
    );
    for violation in control_flow.missing_guard(query) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "missing authorize guard"));
    }
    Ok(())
}

#[polint::rule(
    id = "local/thin-registered-from-cargo-env",
    description = "Registered only when the cargo [env] table reaches the host",
    severity = "warn"
)]
fn thin_registered_from_cargo_env(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    if let Some((_, first)) = imports.edges().next() {
        ctx.warn(&first.span, "rule registered from the cargo environment ran");
    }
    Ok(())
}

#[polint::rule(
    id = "local/thin-panics",
    description = "Panics while it runs; reported as an internal error",
    severity = "warn"
)]
fn thin_panics(_ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    if imports.edges().next().is_some() {
        panic!("a rule body that panics");
    }
    Ok(())
}

#[polint::rule(
    id = "local/thin-registered-from-file",
    description = "Registered only when a repository file exists",
    severity = "warn"
)]
fn thin_registered_from_file(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    if let Some((_, first)) = imports.edges().next() {
        ctx.warn(&first.span, "rule registered from a repository file ran");
    }
    Ok(())
}

fn main() -> ExitCode {
    let mut rules = vec![thin_import_and_guard(), thin_panics()];
    if std::path::Path::new("register-from-file").exists() {
        rules.push(thin_registered_from_file());
    }
    if std::env::var_os("POLINT_TEST_CARGO_ENV").is_some() {
        rules.push(thin_registered_from_cargo_env());
    }
    polint::runner::run_cli(rules)
}
"#,
        );

        let check_out = stdout_string(
            polint_cmd()
                .current_dir(dir.path())
                .args([
                    "check",
                    "--format",
                    "json",
                    "--fail-on",
                    "none",
                    "--no-cache",
                ])
                .assert()
                .success(),
        );
        assert!(
            host.exists(),
            "parity check must build a fresh host binary at {}",
            host.display()
        );
        let inspect_out = stdout_string(
            polint_cmd()
                .current_dir(dir.path())
                .args(["inspect", "rule", "--format", "json"])
                .assert()
                .success(),
        );
        (check_out, inspect_out, dir, host, root_guard)
    };

    let (thin_check, thin_inspect, thin_dir, host, _thin_guard) =
        run_pack(r#", default-features = false, features = ["sdk"]"#, "thin");
    let (embedded_check, embedded_inspect, _embedded_dir, _embedded_host, _embedded_guard) =
        run_pack("", "embedded");

    assert!(
        thin_check.contains("rule registered from the cargo environment ran"),
        "the host is probed with the environment it runs in: {thin_check}"
    );
    for setting in [
        "Integer(3)",
        "Float(0.5)",
        "Boolean(true)",
        "year: 2026, month: 3, day: 1",
        "offset: Some(Z)",
        "Integer(1)",
        "String(\\\"value\\\")",
    ] {
        assert!(
            thin_check.contains(setting),
            "the rule reads its `{setting}` setting in a thin host: {thin_check}"
        );
    }
    assert!(
        thin_check.contains("local/thin-panics") && thin_check.contains("rule panicked"),
        "a rule that panics in a thin host is reported as an internal error: {thin_check}"
    );
    for problem in [
        "the cargo [env] table did not reach the rule host",
        "a value the cargo [env] table forces did not reach the rule host",
        "the forced job count does not size the rule host's workers",
        "a process inheriting standard input failed",
    ] {
        assert!(!thin_check.contains(problem), "{problem}: {thin_check}");
    }
    let thin_json: serde_json::Value = serde_json::from_str(&thin_check).unwrap();
    let diagnostics = thin_json["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.iter().any(|diag| diag["message"]
            .as_str()
            .unwrap_or("")
            .contains("forbidden import")),
        "thin SDK host must emit import diagnostic: {thin_check}"
    );
    assert!(
        diagnostics.iter().any(|diag| diag["message"]
            .as_str()
            .unwrap_or("")
            .contains("missing authorize guard")),
        "thin SDK host must emit ControlFlow RPC diagnostic: {thin_check}"
    );
    assert_eq!(
        thin_check, embedded_check,
        "thin SDK check JSON must match embedded engine byte-for-byte"
    );
    assert_eq!(
        thin_inspect, embedded_inspect,
        "thin SDK inspect JSON must match embedded engine byte-for-byte"
    );

    #[cfg(target_os = "linux")]
    assert!(
        thin_check.contains("legacy/other"),
        "a file whose name is not UTF-8 is still checked: {thin_check}"
    );

    // Run directly, a thin host hands `check` to the installed engine, and only
    // to one that speaks its protocol.
    let direct = |engine: &std::path::Path| {
        let mut command = assert_cmd::Command::new(&host);
        command
            .current_dir(thin_dir.path())
            .env("CARGO_INCREMENTAL", "0")
            .env("POLINT_ENGINE_BIN", engine)
            // Run without cargo, as a user would run the built binary; cargo
            // would otherwise supply the `[env]` table.
            .env("POLINT_TEST_CARGO_ENV", "from-cargo-config")
            .env("POLINT_RULES_TARGET_DIR", &target_dir)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_PROFILE", "dev")
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ]);
        command.assert()
    };
    let delegated = stdout_string(direct(&assert_cmd::cargo::cargo_bin("polint")).success());
    assert_eq!(
        delegated, thin_check,
        "a directly run thin host reports what `polint check` reports"
    );
    // Its `inspect rule` is the engine's too, with resolved settings and
    // capability support.
    let delegated_inspect = stdout_string(
        assert_cmd::Command::new(&host)
            .current_dir(thin_dir.path())
            .env("CARGO_INCREMENTAL", "0")
            .env("POLINT_ENGINE_BIN", assert_cmd::cargo::cargo_bin("polint"))
            .env("POLINT_TEST_CARGO_ENV", "from-cargo-config")
            .env("POLINT_RULES_TARGET_DIR", &target_dir)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_PROFILE", "dev")
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    // Every field but `host_path`, which names the binary that was inspected.
    let without_host_path = |text: &str| {
        let mut report: serde_json::Value = serde_json::from_str(text).unwrap();
        for rule in report["rules"].as_array_mut().unwrap() {
            assert!(rule["host_path"].is_string(), "{rule}");
            rule.as_object_mut().unwrap().remove("host_path");
        }
        report
    };
    assert_eq!(
        without_host_path(&delegated_inspect),
        without_host_path(&thin_inspect),
        "a directly run thin host inspects as `polint inspect rule` does"
    );
    // A rule added to the pack after a check is planned on the next one.
    let main_rs = thin_dir.path().join(".polint/rules/src/main.rs");
    let source = std::fs::read_to_string(&main_rs).unwrap();
    let source = source.replace(
        "let mut rules = vec![thin_import_and_guard(), thin_panics()];",
        "let mut rules = vec![thin_import_and_guard(), thin_panics(), thin_added_after_first_check()];",
    ) + r#"
#[polint::rule(
    id = "local/thin-added-after-first-check",
    description = "Registered after the pack's first check",
    severity = "warn"
)]
fn thin_added_after_first_check(ctx: &mut RuleCtx<'_>, imports: Imports<'_>) -> RuleResult {
    if let Some((_, first)) = imports.edges().next() {
        ctx.warn(&first.span, "added rule ran");
    }
    Ok(())
}
"#;
    std::fs::write(&main_rs, source).unwrap();
    let after_edit = stdout_string(
        polint_cmd()
            .current_dir(thin_dir.path())
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ])
            .assert()
            .success(),
    );
    assert!(
        after_edit.contains("added rule ran"),
        "the rule added after the first check runs: {after_edit}"
    );

    // Without a cargo config, a rule a pack registers from its environment
    // still follows that environment run to run.
    std::fs::remove_file(thin_dir.path().join(".cargo/config.toml")).unwrap();
    let registered = |with_variable: bool| {
        let mut command = polint_cmd();
        command.current_dir(thin_dir.path());
        if with_variable {
            command.env("POLINT_TEST_CARGO_ENV", "from-the-shell");
        }
        // With caches on: no cache stands between a host and the rules it
        // registers.
        stdout_string(
            command
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
        .contains("rule registered from the cargo environment ran")
    };
    assert!(!registered(false), "no variable, no rule");
    assert!(
        registered(true),
        "the variable registers the rule on the next run"
    );
    assert!(!registered(false), "and its absence unregisters it again");

    // A pack may register a rule by a repository file; the next check, with
    // its caches on, plans it as an embedded host would.
    let registered_from_file = || {
        stdout_string(
            polint_cmd()
                .current_dir(thin_dir.path())
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
        .contains("rule registered from a repository file ran")
    };
    assert!(!registered_from_file(), "no file, no rule");
    std::fs::write(thin_dir.path().join("register-from-file"), "").unwrap();
    assert!(
        registered_from_file(),
        "the rule the file registers is planned on the next check"
    );

    let missing = direct(&thin_dir.path().join("no-such-polint")).failure();
    assert!(
        String::from_utf8_lossy(&missing.get_output().stderr).contains("could not spawn"),
        "a missing engine binary is named in the error"
    );

    // A host that stops before reporting, or writes into the reply stream,
    // fails the check instead of hanging or passing.
    for (variable, expected) in [
        (
            "POLINT_TEST_RULE_EXITS_EARLY",
            "exited without sending results",
        ),
        ("POLINT_TEST_RULE_PRINTS", "protocol failed"),
    ] {
        let failed = polint_cmd()
            .current_dir(thin_dir.path())
            .env(variable, "1")
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "--no-cache",
            ])
            .assert()
            .failure();
        let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
        assert!(
            stderr.contains(expected),
            "{variable}: expected `{expected}`, got: {stderr}"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // An engine that predates thin-SDK hosts ignores the delegation and
        // reports a clean run.
        let old_engine = thin_dir.path().join("old-polint");
        std::fs::write(
            &old_engine,
            "#!/bin/sh\necho '{\"diagnostics\":[]}'\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&old_engine, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = direct(&old_engine).failure();
        let stderr = String::from_utf8_lossy(&refused.get_output().stderr).into_owned();
        assert!(
            stderr.contains("cannot run it"),
            "an engine without thin-SDK support is refused, got: {stderr}"
        );

        // An engine of another snapshot protocol is refused by name.
        let other_engine = thin_dir.path().join("other-protocol-polint");
        std::fs::write(
            &other_engine,
            "#!/bin/sh\nif [ \"$1\" = \"__polint-engine-info\" ]; then\n  echo '{\"magic\":\"polint-engine-info-v1\",\"protocol_version\":999,\"version\":\"9.9.9\"}'\n  exit 0\nfi\necho '{\"diagnostics\":[]}'\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&other_engine, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = direct(&other_engine).failure();
        let stderr = String::from_utf8_lossy(&refused.get_output().stderr).into_owned();
        assert!(
            stderr.contains("(polint 9.9.9, protocol 999)"),
            "an engine of another protocol is refused naming it, got: {stderr}"
        );
    }

    // A host started by an engine it delegated to never delegates again.
    let recursed = assert_cmd::Command::new(&host)
        .current_dir(thin_dir.path())
        .env("POLINT_DELEGATED_FROM_HOST", "1")
        .env("POLINT_ENGINE_BIN", assert_cmd::cargo::cargo_bin("polint"))
        .args(["check", "--format", "json"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&recursed.get_output().stderr).into_owned();
    assert!(
        stderr.contains("must be executed via `polint check`"),
        "a delegated host does not delegate again, got: {stderr}"
    );

    // An engine that starts a thin host as an embedded one (with its private
    // `--kind` argument) gets a clear error rather than a delegation it rejects.
    let as_embedded = assert_cmd::Command::new(&host)
        .current_dir(thin_dir.path())
        .env("POLINT_ENGINE_BIN", assert_cmd::cargo::cargo_bin("polint"))
        .args([
            "check",
            "--format",
            "json",
            "--fail-on",
            "none",
            "--kind",
            "check",
        ])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&as_embedded.get_output().stderr).into_owned();
    assert!(
        stderr.contains("as an embedded one"),
        "a thin host started as an embedded one says so, got: {stderr}"
    );
}

#[test]
fn new_rule_scaffolds_release_incremental_defaults_unless_config_or_env_conflicts() {
    let run_new_rule = |dir: &Path, cargo_home: &Path, extra_env: &[(&str, &str)]| {
        let mut command = polint_cmd();
        command
            .current_dir(dir)
            .env("CARGO_HOME", cargo_home)
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_BUILD_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL");
        for (name, value) in extra_env {
            command.env(name, value);
        }
        command
            .args(["new-rule", "ts", "no-raw-colors"])
            .assert()
            .success();
        fs::read_to_string(dir.join(".polint/rules/Cargo.toml")).unwrap()
    };

    // Clean standalone pack under an unrelated outer workspace still emits the pair.
    let clean = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    write_file(
        &clean.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[profile.release]\nincremental = false\n",
    );
    let manifest = run_new_rule(clean.path(), home.path(), &[]);
    assert!(
        manifest.contains("[profile.release]\nincremental = true\n"),
        "expected release incremental = true in scaffolded Cargo.toml:\n{manifest}"
    );
    assert!(
        manifest.contains("[profile.release.package.\"*\"]\nincremental = false\n"),
        "expected wildcard dependency incremental = false in scaffolded Cargo.toml:\n{manifest}"
    );

    // Existing pack manifests are never rewritten when adding another rule.
    let existing_manifest = "[package]\nname = \"polint-local-rules\"\nversion = \"0.1.0\"\n\
                             edition = \"2024\"\n\n[dependencies]\npolint = \"0.1.0\"\n\n[workspace]\n";
    fs::write(
        clean.path().join(".polint/rules/Cargo.toml"),
        existing_manifest,
    )
    .unwrap();
    polint_cmd()
        .current_dir(clean.path())
        .env("CARGO_HOME", home.path())
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .args(["new-rule", "ts", "second-rule"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(clean.path().join(".polint/rules/Cargo.toml")).unwrap(),
        existing_manifest,
        "adding a rule to an existing pack must never rewrite its Cargo.toml"
    );

    // Transient global incremental env vars override Cargo.toml at build time
    // and must not strip the release tables from committed scaffolded manifests.
    for (var, value) in [
        ("CARGO_INCREMENTAL", "0"),
        ("CARGO_BUILD_INCREMENTAL", "false"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let manifest = run_new_rule(dir.path(), home.path(), &[(var, value)]);
        assert!(
            manifest.contains("[profile.release]\nincremental = true\n")
                && manifest.contains("[profile.release.package.\"*\"]\nincremental = false\n"),
            "{var}={value} must not suppress release profile tables in scaffold:\n{manifest}"
        );
    }

    // Release-profile-specific env overrides suppress emitting the release tables.
    for (var, value) in [
        ("CARGO_PROFILE_RELEASE_INCREMENTAL", "false"),
        ("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL", "false"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let manifest = run_new_rule(dir.path(), home.path(), &[(var, value)]);
        assert!(
            !manifest.contains("[profile.release"),
            "{var}={value} must suppress release profile tables in scaffold:\n{manifest}"
        );
    }

    // Conflicting, included, or malformed Cargo configs suppress emitting the pair.
    for config in [
        "[build]\nincremental = false\n",
        "[profile.release]\nincremental = false\n",
        "[profile.release.package.\"*\"]\nincremental = true\n",
        "include = [\"extra.toml\"]\n",
        "[profile.release\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            &dir.path().join(".cargo/extra.toml"),
            "[build]\nincremental = false\n",
        );
        write_file(&dir.path().join(".cargo/config.toml"), config);
        let manifest = run_new_rule(dir.path(), home.path(), &[]);
        assert!(
            !manifest.contains("[profile.release"),
            "config `{config}` must suppress release profile tables in scaffold:\n{manifest}"
        );
    }

    // Parent and Cargo home configs are honored too.
    let parent = tempfile::tempdir().unwrap();
    let child_repo = parent.path().join("repo");
    fs::create_dir_all(&child_repo).unwrap();
    write_file(
        &parent.path().join(".cargo/config.toml"),
        "[build]\nincremental = false\n",
    );
    let parent_manifest = run_new_rule(&child_repo, home.path(), &[]);
    assert!(
        !parent_manifest.contains("[profile.release"),
        "parent .cargo/config.toml must suppress release profile tables:\n{parent_manifest}"
    );

    let home_dir = tempfile::tempdir().unwrap();
    write_file(
        &home_dir.path().join("config.toml"),
        "[profile.release]\nincremental = false\n",
    );
    let repo_with_home = tempfile::tempdir().unwrap();
    let home_manifest = run_new_rule(repo_with_home.path(), home_dir.path(), &[]);
    assert!(
        !home_manifest.contains("[profile.release"),
        "CARGO_HOME config must suppress release profile tables:\n{home_manifest}"
    );
}

#[cfg(feature = "lang-typescript")]
#[test]
fn scaffolded_pack_supports_direct_cargo_test_release_and_release_polint_check() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = tempfile::tempdir().unwrap();
    let mut offline_ready = false;
    #[cfg(unix)]
    {
        let real_home = std::env::var_os("CARGO_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".cargo"))
            });
        // Reuse read-only index and `.crate` tarballs from the host registry
        // while keeping `registry/src` and `.package-cache` inside the temp
        // `CARGO_HOME` so Cargo never writes into the developer's `~/.cargo`.
        if let Some(real_home) = real_home {
            let real_registry = real_home.join("registry");
            let temp_registry = home.path().join("registry");
            let index = real_registry.join("index");
            let cache = real_registry.join("cache");
            if index.exists() && cache.exists() {
                fs::create_dir_all(&temp_registry).unwrap();
                let _ = std::os::unix::fs::symlink(&index, temp_registry.join("index"));
                let _ = std::os::unix::fs::symlink(&cache, temp_registry.join("cache"));
                offline_ready = true;
            }
        }
    }
    let release_target = tempfile::tempdir().unwrap();

    polint_cmd()
        .current_dir(root)
        .env("CARGO_HOME", home.path())
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL")
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(root)
        .env("CARGO_HOME", home.path())
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL")
        .args(["new-rule", "ts", "no-raw-colors"])
        .assert()
        .success();

    let manifest_path = root.join(".polint/rules/Cargo.toml");
    let generated = fs::read_to_string(&manifest_path).unwrap();
    assert!(
        generated.contains("[profile.release]\nincremental = true\n")
            && generated.contains("[profile.release.package.\"*\"]\nincremental = false\n"),
        "scaffolded manifest must contain release incremental tables:\n{generated}"
    );
    point_generated_rule_pack_at_local_polint(root);
    // Seed the workspace lockfile so offline resolution matches cached `.crate` tarballs.
    if offline_ready {
        fs::copy(
            repo_root().join("Cargo.lock"),
            root.join(".polint/rules/Cargo.lock"),
        )
        .unwrap();
    }
    let pointed = fs::read_to_string(&manifest_path).unwrap();
    let pack_name = pointed
        .lines()
        .find_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
        .expect("package name in Cargo.toml")
        .to_string();
    let pack_crate = pack_name.replace('-', "_");

    // Add a unit test to the scaffolded rule module so direct `cargo test --release` executes it.
    let rule_rs = root.join(".polint/rules/src/no_raw_colors.rs");
    let rule_src = fs::read_to_string(&rule_rs).unwrap();
    fs::write(
        &rule_rs,
        format!(
            "{rule_src}\n#[cfg(test)]\nmod unit_tests {{\n    #[test]\n    fn smoke_unit_test() {{ assert_eq!(1 + 1, 2); }}\n}}\n"
        ),
    )
    .unwrap();
    write_file(
        &root.join("src/theme.ts"),
        "export const placeholder = \"replace me\";\n",
    );

    // Direct `cargo test --release` (no manual `--config`) uses the scaffolded
    // release tables: incremental for the pack, non-incremental for dependencies.
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut test_cmd = std::process::Command::new(&cargo);
    test_cmd
        .current_dir(root.join(".polint/rules"))
        .args(["test", "--release"])
        .env("CARGO_TARGET_DIR", release_target.path())
        .env("CARGO_HOME", home.path())
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL");
    if offline_ready {
        test_cmd.arg("--offline").env("CARGO_NET_OFFLINE", "true");
    }
    let test_output = test_cmd.output().expect("run direct cargo test --release");
    assert!(
        test_output.status.success(),
        "direct cargo test --release failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&test_output.stdout),
        String::from_utf8_lossy(&test_output.stderr)
    );
    let inc_dirs: Vec<String> = fs::read_dir(release_target.path().join("release/incremental"))
        .expect("release/incremental directory should exist")
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        inc_dirs
            .iter()
            .any(|name| name.starts_with(&format!("{pack_crate}-"))),
        "direct cargo test --release should create incremental state for the pack: {inc_dirs:?}"
    );
    assert!(
        !inc_dirs.iter().any(|name| name.starts_with("polint-")),
        "direct cargo test --release must not create incremental state for polint dependency: {inc_dirs:?}"
    );

    // Running `polint check --format json` in default release mode runs the
    // generated public-SDK rule and emits its real diagnostic.
    let mut check_cmd = polint_cmd();
    check_cmd
        .current_dir(root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", release_target.path())
        .env("CARGO_HOME", home.path())
        .env_remove("POLINT_RULES_PROFILE")
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL");
    if offline_ready {
        check_cmd.env("CARGO_NET_OFFLINE", "true");
    }
    let report = stdout_json(
        check_cmd
            .args([
                "check",
                "--format",
                "json",
                "--fail-on",
                "none",
                "src/theme.ts",
            ])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostic_files(&report, "custom/no-raw-colors"),
        vec!["src/theme.ts"],
        "generated public-SDK rule must emit real diagnostic through release polint check: {report}"
    );
}

#[cfg(unix)]
#[test]
fn polint_test_real_thin_sdk_pack_builds_once_across_multiple_fixtures() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_polint_test_rule_repo(root, "design token");

    // Add two more fixtures alongside `basic` (a clean case and a failing expectation case).
    write_file(
        &root.join(".polint/tests/rules/no_raw_colors/clean/polint-test.toml"),
        "rule = \"local/no-raw-colors\"\npaths = [\"src/**\"]\n",
    );
    write_file(
        &root.join(".polint/tests/rules/no_raw_colors/clean/src/ok.ts"),
        "export const color = \"var(--brand)\";\n",
    );
    write_file(
        &root.join(".polint/tests/rules/no_raw_colors/mismatch/polint-test.toml"),
        "rule = \"local/no-raw-colors\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/no-raw-colors\"\nfile = \"src/example.ts\"\nseverity = \"error\"\nmessage_contains = \"does not match\"\n",
    );
    write_file(
        &root.join(".polint/tests/rules/no_raw_colors/mismatch/src/example.ts"),
        "export const color = \"#ff0000\";\n",
    );

    let tools = tempfile::tempdir().unwrap();
    let rec_log = tools.path().join("cargo-invocations");
    let rec_cargo = tools.path().join("recording-cargo");
    let real_cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    write_file(
        &rec_cargo,
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" != \"-V\" ]; then echo \"$*\" >> {}; fi\n\
             exec {real_cargo} \"$@\"\n",
            rec_log.display()
        ),
    );
    fs::set_permissions(&rec_cargo, fs::Permissions::from_mode(0o755)).unwrap();

    let stdout = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CARGO", &rec_cargo)
            .args(["test", "--format", "json"])
            .assert()
            .failure(),
    );
    let report: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout was not test JSON: {error}\n{stdout}"));
    assert_eq!(report["summary"]["total"], 3, "{stdout}");
    assert_eq!(report["summary"]["passed"], 2, "{stdout}");
    assert_eq!(report["summary"]["failed"], 1, "{stdout}");
    assert_rule_test_json_is_public(&stdout, root);

    let recorded = fs::read_to_string(&rec_log).expect("cargo invocations recorded");
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "real thin-SDK pack across 3 fixtures must perform exactly 1 Cargo build: {lines:?}"
    );
    assert!(lines[0].starts_with("build "), "{lines:?}");
}

#[cfg(feature = "lang-typescript")]
#[test]
fn thin_sdk_stat_shortstat_ignores_baseline_and_formats_stay_consistent() {
    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for esc in chars.by_ref() {
                    if esc.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn run_traced(root: &Path, args: &[&str]) -> (String, String) {
        let output = polint_cmd()
            .current_dir(root)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "polint::thin_host=debug,polint::fs=debug")
            .args(args)
            .output()
            .expect("run polint");
        assert!(
            output.status.success(),
            "polint {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            strip_ansi(&String::from_utf8_lossy(&output.stderr)),
        )
    }

    fn assert_reused_once(stderr: &str, label: &str) {
        assert!(
            stderr.contains("reused=true"),
            "{label}: expected thin-SDK host reuse (`reused=true`), got stderr:\n{stderr}"
        );
        assert!(
            !stderr.contains("reused=false"),
            "{label}: unexpected fallback (`reused=false`), got stderr:\n{stderr}"
        );
        assert_eq!(
            stderr.matches("source discovery and load complete").count(),
            1,
            "{label}: expected exactly one source load on reuse path, got stderr:\n{stderr}"
        );
    }

    fn assert_fallback_used(stderr: &str, label: &str) {
        assert!(
            stderr.contains("reused=false"),
            "{label}: expected thin-SDK host fallback (`reused=false`), got stderr:\n{stderr}"
        );
        assert!(
            !stderr.contains("reused=true"),
            "{label}: unexpected reuse (`reused=true`), got stderr:\n{stderr}"
        );
        assert_eq!(
            stderr.matches("source discovery and load complete").count(),
            2,
            "{label}: expected two source loads on fallback path, got stderr:\n{stderr}"
        );
    }

    fn parse_pruned_dirs(stderr: &str) -> usize {
        stderr
            .lines()
            .filter(|line| line.contains("source discovery and load complete"))
            .filter_map(|line| {
                let tail = line.split("pruned_dirs=").nth(1)?;
                let digits = tail.split_whitespace().next()?;
                digits.parse::<usize>().ok()
            })
            .sum()
    }

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_no_todo_rule_repo(root, false);

    let polint_toml_path = root.join(".polint.toml");
    let clean_toml = fs::read_to_string(&polint_toml_path).unwrap();

    write_file(
        &root.join("src/a.ts"),
        "// polint-ignore-next-line local/no-todo-literals -- suppressed\nexport const a = \"TODO\";\nexport const b = \"TODO\";\n",
    );
    write_file(&root.join("src/sub/c.ts"), "export const c = \"TODO\";\n");
    write_file(
        &root.join("unrelated/ignored_by_include.ts"),
        "export const u = \"TODO\";\n",
    );

    // 1. Narrowed CLI path prunes outside `src/sub` and reports JSON diagnostics cleanly.
    let (sub_json_raw, sub_json_stderr) = run_traced(
        root,
        &["check", "--format", "json", "--fail-on", "none", "src/sub"],
    );
    let sub_json: serde_json::Value = serde_json::from_str(&sub_json_raw).unwrap();
    assert_eq!(
        diagnostic_files(&sub_json, "local/no-todo-literals"),
        vec!["src/sub/c.ts"]
    );
    assert!(
        sub_json["summary"]["rules"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "JSON output must preserve summary.rules: {sub_json:#?}"
    );
    assert!(
        parse_pruned_dirs(&sub_json_stderr) >= 1,
        "narrowed CLI path should prune unrelated dirs:\n{sub_json_stderr}"
    );

    // 2. Real reuse path: matching single-rule scope takes `reused=true` with a single source load
    // across `--stat`, `--shortstat` (ignores ON/OFF), scoped path, `ignores`, and `baseline`.
    let (reused_stat_on, stderr) = run_traced(root, &["check", "--stat", "--fail-on", "none"]);
    assert_reused_once(&stderr, "check --stat (ignores on)");
    assert!(
        reused_stat_on
            .contains("Scanned 2 files; 2 diagnostics; 1 suppressed by 1 ignore directives"),
        "unexpected --stat output with ignores on:\n{reused_stat_on}"
    );
    assert!(
        reused_stat_on.contains("By language\n  ts: 2\n"),
        "{reused_stat_on}"
    );

    let (reused_shortstat_off, stderr) = run_traced(
        root,
        &[
            "check",
            "--shortstat",
            "--ignore-comments=false",
            "--fail-on",
            "none",
        ],
    );
    assert_reused_once(&stderr, "check --shortstat (ignores off)");
    assert!(
        reused_shortstat_off
            .contains("Scanned 2 files; 3 diagnostics; 0 suppressed by 0 ignore directives"),
        "unexpected --shortstat output with ignores off:\n{reused_shortstat_off}"
    );

    let (reused_scoped_stat, stderr) =
        run_traced(root, &["check", "--stat", "--fail-on", "none", "src/sub"]);
    assert_reused_once(&stderr, "check --stat src/sub");
    assert!(
        reused_scoped_stat
            .contains("Scanned 1 file; 1 diagnostics; 0 suppressed by 0 ignore directives"),
        "unexpected scoped --stat output:\n{reused_scoped_stat}"
    );

    let (reused_ignores_json_raw, stderr) = run_traced(root, &["ignores", "--format", "json"]);
    assert_reused_once(&stderr, "ignores --format json");
    let reused_ignores_json: serde_json::Value =
        serde_json::from_str(&reused_ignores_json_raw).unwrap();
    assert_eq!(
        reused_ignores_json["summary"]["directives"], 1,
        "{reused_ignores_json:#?}"
    );
    assert_eq!(reused_ignores_json["summary"]["active"], 1);
    assert_eq!(reused_ignores_json["summary"]["suppressed_diagnostics"], 1);

    let (reused_ignores_stat, stderr) = run_traced(root, &["ignores", "--stat"]);
    assert_reused_once(&stderr, "ignores --stat");

    let (_, stderr) = run_traced(root, &["baseline", "create"]);
    assert_reused_once(&stderr, "baseline create");
    let reused_baseline_create_yaml =
        fs::read_to_string(root.join(".polint/baseline.yaml")).unwrap();

    let (reused_baseline_json_raw, _) = run_traced(
        root,
        &[
            "check",
            "--baseline",
            "--new-only",
            "--format",
            "json",
            "--fail-on",
            "warn",
            "src/sub",
        ],
    );
    let reused_baseline_json: serde_json::Value =
        serde_json::from_str(&reused_baseline_json_raw).unwrap();
    assert_eq!(
        reused_baseline_json["diagnostics"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "{reused_baseline_json:#?}"
    );

    // Human + `--timings`, AI-friendly, Github, and SARIF format checks.
    let human_baseline = stdout_string(
        polint_cmd()
            .current_dir(root)
            .args([
                "check",
                "--baseline",
                "--new-only",
                "--timings",
                "--fail-on",
                "warn",
                "src/sub",
            ])
            .assert()
            .success(),
    );
    assert!(
        human_baseline.contains("  existing: 1\n"),
        "scoped human baseline must retain RunSummary for out_of_scope/existing:\n{human_baseline}"
    );
    assert!(
        human_baseline.contains("  out_of_scope: 1\n"),
        "scoped human baseline must count out-of-scope entries:\n{human_baseline}"
    );
    assert!(
        human_baseline.contains("local/no-todo-literals"),
        "--timings in human mode must retain rule execution rows:\n{human_baseline}"
    );

    let ai_stdout = stdout_string(
        polint_cmd()
            .current_dir(root)
            .args([
                "check",
                "--baseline",
                "--new-only",
                "--format",
                "ai-friendly",
                "--fail-on",
                "warn",
                "src/sub",
            ])
            .assert()
            .success(),
    );
    assert!(!ai_stdout.is_empty());
    let latest_ai: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join(".polint/output/latest.json")).unwrap())
            .unwrap();
    assert!(
        latest_ai["summary"]["rules"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "ai-friendly report must retain summary.rules: {latest_ai:#?}"
    );

    let github_out = stdout_string(
        polint_cmd()
            .current_dir(root)
            .args([
                "check",
                "--format",
                "github",
                "--fail-on",
                "none",
                "src/sub",
            ])
            .assert()
            .success(),
    );
    assert!(github_out.contains("file=src/sub/c.ts"), "{github_out}");

    let sarif_out = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "sarif", "--fail-on", "none", "src/sub"])
            .assert()
            .success(),
    );
    assert_eq!(sarif_out["runs"][0]["results"].as_array().unwrap().len(), 1);

    // `baseline update` also reuses the thin-SDK host DB when scopes match.
    write_file(&root.join("src/sub/c.ts"), "export const c = \"DONE\";\n");
    let (_, stderr) = run_traced(root, &["baseline", "update"]);
    assert_reused_once(&stderr, "baseline update");
    let reused_baseline_update_yaml =
        fs::read_to_string(root.join(".polint/baseline.yaml")).unwrap();
    assert_ne!(reused_baseline_update_yaml, reused_baseline_create_yaml);
    write_file(&root.join("src/sub/c.ts"), "export const c = \"TODO\";\n");

    // 3. Reuse-vs-fallback parity: add an unregistered rule scoped to a non-existent
    // directory so `kernel_scope != expected_scope` forces fallback over the exact
    // same on-disk file population, and verify identical output across every command.
    let mut noop_mismatch_toml = clean_toml.clone();
    noop_mismatch_toml.push_str(
        r#"
[[rules.config]]
id = "local/other-unregistered-noop"
severity = "warn"
files = ["nonexistent_scope/**/*.ts"]
"#,
    );
    fs::write(&polint_toml_path, &noop_mismatch_toml).unwrap();

    let (fallback_stat_on, stderr) = run_traced(root, &["check", "--stat", "--fail-on", "none"]);
    assert_fallback_used(&stderr, "fallback check --stat");
    assert_eq!(fallback_stat_on, reused_stat_on);

    let (fallback_shortstat_off, stderr) = run_traced(
        root,
        &[
            "check",
            "--shortstat",
            "--ignore-comments=false",
            "--fail-on",
            "none",
        ],
    );
    assert_fallback_used(&stderr, "fallback check --shortstat (ignores off)");
    assert_eq!(fallback_shortstat_off, reused_shortstat_off);

    let (fallback_scoped_stat, stderr) =
        run_traced(root, &["check", "--stat", "--fail-on", "none", "src/sub"]);
    assert_fallback_used(&stderr, "fallback check --stat src/sub");
    assert_eq!(fallback_scoped_stat, reused_scoped_stat);

    let (fallback_ignores_json_raw, stderr) = run_traced(root, &["ignores", "--format", "json"]);
    assert_fallback_used(&stderr, "fallback ignores --format json");
    let fallback_ignores_json: serde_json::Value =
        serde_json::from_str(&fallback_ignores_json_raw).unwrap();
    assert_eq!(fallback_ignores_json, reused_ignores_json);

    let (fallback_ignores_stat, stderr) = run_traced(root, &["ignores", "--stat"]);
    assert_fallback_used(&stderr, "fallback ignores --stat");
    assert_eq!(fallback_ignores_stat, reused_ignores_stat);

    let (_, stderr) = run_traced(root, &["baseline", "create", "--force"]);
    assert_fallback_used(&stderr, "fallback baseline create");
    let fallback_baseline_create_yaml =
        fs::read_to_string(root.join(".polint/baseline.yaml")).unwrap();
    assert_eq!(fallback_baseline_create_yaml, reused_baseline_create_yaml);

    let (fallback_baseline_json_raw, _) = run_traced(
        root,
        &[
            "check",
            "--baseline",
            "--new-only",
            "--format",
            "json",
            "--fail-on",
            "warn",
            "src/sub",
        ],
    );
    let fallback_baseline_json: serde_json::Value =
        serde_json::from_str(&fallback_baseline_json_raw).unwrap();
    assert_eq!(
        fallback_baseline_json["diagnostics"],
        reused_baseline_json["diagnostics"]
    );
    assert_eq!(
        fallback_baseline_json["baseline"],
        reused_baseline_json["baseline"]
    );

    write_file(&root.join("src/sub/c.ts"), "export const c = \"DONE\";\n");
    let (_, stderr) = run_traced(root, &["baseline", "update"]);
    assert_fallback_used(&stderr, "fallback baseline update");
    let fallback_baseline_update_yaml =
        fs::read_to_string(root.join(".polint/baseline.yaml")).unwrap();
    assert_eq!(fallback_baseline_update_yaml, reused_baseline_update_yaml);
    write_file(&root.join("src/sub/c.ts"), "export const c = \"TODO\";\n");

    // 4. Genuine scope-mismatch fallback preserves extra configured files on `--only-rule`.
    let mut extra_scope_toml = clean_toml.replace(
        "include = [\"src/**\"]",
        "include = [\"src/**\", \"extra/**\"]",
    );
    extra_scope_toml.push_str(
        r#"
[[rules.config]]
id = "local/other-unregistered-rule"
severity = "warn"
files = ["extra/**/*.ts"]
"#,
    );
    fs::write(&polint_toml_path, extra_scope_toml).unwrap();
    write_file(&root.join("extra/d.ts"), "export const d = \"DONE\";\n");

    let (only_rule_stat, stderr) = run_traced(
        root,
        &[
            "check",
            "--stat",
            "--only-rule",
            "local/no-todo-literals",
            "--fail-on",
            "none",
        ],
    );
    assert_fallback_used(&stderr, "check --stat --only-rule genuine mismatch");
    assert!(
        only_rule_stat
            .contains("Scanned 3 files; 2 diagnostics; 1 suppressed by 1 ignore directives"),
        "scope-mismatch fallback must preserve full configured counts:\n{only_rule_stat}"
    );

    // 5. Rule-scope pruning runs identically with cache ON (`rayon::join`) and `--no-cache`,
    // and skips unreadable entries inside pruned unrelated subtrees.
    let wide_include_toml = clean_toml.replace("include = [\"src/**\"]", "include = [\"**/*\"]");
    fs::write(&polint_toml_path, wide_include_toml).unwrap();
    write_file(
        &root.join("unrelated/dir_a/x.ts"),
        "export const x = \"TODO\";\n",
    );
    write_file(
        &root.join("unrelated/dir_b/y.ts"),
        "export const y = \"TODO\";\n",
    );

    #[cfg(unix)]
    struct RestorePermissions(PathBuf);
    #[cfg(unix)]
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    #[cfg(unix)]
    let _restricted_guard = {
        use std::os::unix::fs::PermissionsExt;
        let restricted = root.join("unrelated/restricted");
        write_file(
            &restricted.join("secret.ts"),
            "export const s = \"TODO\";\n",
        );
        fs::set_permissions(&restricted, fs::Permissions::from_mode(0o000)).unwrap();
        RestorePermissions(restricted)
    };

    let (cached_json_raw, cached_stderr) =
        run_traced(root, &["check", "--format", "json", "--fail-on", "none"]);
    let (nocache_json_raw, nocache_stderr) = run_traced(
        root,
        &[
            "check",
            "--no-cache",
            "--format",
            "json",
            "--fail-on",
            "none",
        ],
    );
    assert!(
        parse_pruned_dirs(&cached_stderr) >= 1,
        "cache-enabled rule-scoped check must prune unrelated dirs:\n{cached_stderr}"
    );
    assert!(
        parse_pruned_dirs(&nocache_stderr) >= 1,
        "--no-cache rule-scoped check must prune unrelated dirs:\n{nocache_stderr}"
    );
    let cached_json: serde_json::Value = serde_json::from_str(&cached_json_raw).unwrap();
    let nocache_json: serde_json::Value = serde_json::from_str(&nocache_json_raw).unwrap();
    assert_eq!(cached_json["diagnostics"], nocache_json["diagnostics"]);
    assert_eq!(
        diagnostic_files(&cached_json, "local/no-todo-literals"),
        vec!["src/a.ts", "src/sub/c.ts"]
    );
}

#[cfg(feature = "lang-typescript")]
#[test]
fn multi_host_stat_and_ignores_apply_across_combined_host_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules-a", ".polint/rules-b"]

[[rules.config]]
id = "local/rule-a"
severity = "warn"
files = ["src/**/*.ts"]

[[rules.config]]
id = "local/rule-b"
severity = "warn"
files = ["src/**/*.ts"]
"#,
    );

    for (dir, pkg_name, rule_id, needle) in [
        (".polint/rules-a", "polint-rules-a", "local/rule-a", "ALPHA"),
        (".polint/rules-b", "polint-rules-b", "local/rule-b", "BETA"),
    ] {
        write_file(
            &root.join(format!("{dir}/Cargo.toml")),
            &format!(
                r#"[package]
name = "{pkg_name}"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#
            ),
        );
        write_file(
            &root.join(format!("{dir}/src/main.rs")),
            &format!(
                r#"use std::process::ExitCode;
use polint::sdk::prelude::*;

#[polint::rule(
    id = "{rule_id}",
    description = "Disallow marker {needle}.",
    severity = "warn"
)]
fn check_marker(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {{
    let rule_id = ctx.rule_id().to_string();
    for literal in literals.iter() {{
        let file = ctx.file_path(literal.file);
        if file_in_scope(ctx.options(), &file) && literal.value.contains("{needle}") {{
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                file,
                literal.span.diagnostic_range(),
                "Found {needle} marker.",
            ));
        }}
    }}
    Ok(())
}}

fn main() -> ExitCode {{
    polint::runner::run_cli(vec![check_marker()])
}}
"#
            ),
        );
    }

    write_file(
        &root.join("src/app.ts"),
        "// polint-ignore-next-line local/rule-b -- suppressed across second host\nexport const b = \"BETA\";\nexport const a = \"ALPHA\";\n",
    );

    let json = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(
        diagnostics_for_rule(&json, "local/rule-a").len(),
        1,
        "{json:#?}"
    );
    assert_eq!(
        diagnostics_for_rule(&json, "local/rule-b").len(),
        0,
        "{json:#?}"
    );
    assert_eq!(
        diagnostics_for_rule(&json, "polint/unused-ignore").len(),
        0,
        "multi-host ignore must see second host diagnostics: {json:#?}"
    );

    let stat_out = stdout_string(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--stat", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        stat_out.contains("Scanned 1 file; 1 diagnostics; 1 suppressed by 1 ignore directives"),
        "multi-host --stat mismatch:\n{stat_out}"
    );
}

#[cfg(feature = "lang-typescript")]
#[test]
fn external_rule_pack_indexed_views_and_scope_agree_across_thin_and_embedded_hosts() {
    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    let rule_source = r#"use std::process::ExitCode;
use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/indexed-graph-and-scope",
    description = "Verify ResolvedImports, ModuleGraphFacts BFS, and scope helpers.",
    severity = "warn"
)]
fn indexed_graph_and_scope(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    imports: Imports<'_>,
    resolved: ResolvedImports<'_>,
    graph: ModuleGraphFacts<'_>,
) -> RuleResult {
    let in_scope_paths: Vec<&str> = files
        .in_scope(ctx.options())
        .map(|file| file.relative_path.as_str())
        .collect();
    let glob_paths: Vec<&str> = files
        .matching_globs(ctx.options())
        .map(|file| file.relative_path.as_str())
        .collect();

    let expected_in_scope: Vec<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .filter(|path| file_in_scope(ctx.options(), path))
        .collect();
    let expected_globs: Vec<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .filter(|path| file_matches_globs(ctx.options(), path))
        .collect();
    assert_eq!(in_scope_paths, expected_in_scope);
    assert_eq!(glob_paths, expected_globs);
    assert!(glob_matches("./src/**/*.ts", "src/entry.ts"));
    assert!(glob_matches("**/generated/**", "src/generated/out.ts"));

    let entry = files
        .iter()
        .find(|file| file.relative_path == "src/entry.ts")
        .expect("entry file present");
    let cycle_a = files
        .iter()
        .find(|file| file.relative_path == "src/a.ts")
        .expect("cycle_a file present");
    let leaf = files
        .iter()
        .find(|file| file.relative_path == "src/leaf.ts")
        .expect("leaf file present");

    let ext_resolved: Vec<_> = resolved.by_specifier("node:path").collect();
    assert_eq!(ext_resolved.len(), 1);
    assert_eq!(ext_resolved[0].status, ResolutionStatus::External);
    for import in imports.for_file(entry.id) {
        assert!(resolved.for_import(import.id).is_some());
    }

    let entry_node = graph.node_for_file(entry.id).expect("entry node");
    let leaf_node = graph.node_for_file(leaf.id).expect("leaf node");
    let reachable_labels: Vec<String> = graph
        .reachable_from(entry_node)
        .into_iter()
        .filter_map(|id| graph.nodes().iter().find(|n| n.id == id))
        .map(|n| n.label.clone())
        .collect();

    let summary = format!(
        "in_scope={} globs={} ext={} entry_out={} entry_to_a={} leaf_in={} pkg_hits={} reachable={}",
        in_scope_paths.join(","),
        glob_paths.join(","),
        ext_resolved.len(),
        graph.edges_from_file(entry.id).count(),
        graph.imports_between(entry.id, cycle_a.id).count(),
        graph.incoming(leaf_node).count(),
        graph.nodes_for_package("src/a.ts").count(),
        reachable_labels.join(","),
    );
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        entry.relative_path.clone(),
        DiagnosticRange::point(1, 1),
        summary,
    ));
    Ok(())
}

#[polint::rule(
    id = "review/indexed-changed-files",
    description = "Verify ChangedFiles path and line lookups under review.",
    severity = "warn",
    kind = "review"
)]
fn indexed_changed_files(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    if changes.contains_path("src/entry.ts") && !changes.contains_path("src/leaf.ts") {
        let lines = changes.lines_for("src/entry.ts");
        let anchor = lines.first().map(|&(lo, _)| lo).unwrap_or(1);
        let all_changed: Vec<&str> = changes.iter().map(|entry| entry.path()).collect();
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            "src/entry.ts".to_string(),
            DiagnosticRange::point(anchor, 1),
            format!(
                "changed={} ranges={}",
                all_changed.join(","),
                lines.len()
            ),
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![indexed_graph_and_scope(), indexed_changed_files()])
}
"#;

    let mut check_diags_by_mode = std::collections::BTreeMap::new();
    let mut review_diags_by_mode = std::collections::BTreeMap::new();

    for (mode, dep_suffix) in [
        ("thin", r#", default-features = false, features = ["sdk"]"#),
        ("embedded", ""),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();

        write_file(
            &root.join(".polint.toml"),
            r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]

[[rules.config]]
id = "local/indexed-graph-and-scope"
severity = "warn"
files = ["./src/**/*.ts"]
allow_files = ["**/generated/**"]
allow = ["src/exact_allowed.ts"]
"#,
        );
        write_file(
            &root.join("package.json"),
            r#"{ "name": "sdk-index-fixture", "private": true, "type": "module", "dependencies": { "react": "19.0.0" } }"#,
        );
        write_file(
            &root.join(".polint/rules/Cargo.toml"),
            &format!(
                r#"[package]
name = "polint-rules-sdk-indexes-{mode}"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}"{dep_suffix} }}

[workspace]
"#
            ),
        );
        write_file(&root.join(".polint/rules/src/main.rs"), rule_source);

        // Diamond + cycle + external + unresolved import graph.
        write_file(
            &root.join("src/entry.ts"),
            "import { a } from './a';\nimport { c } from './c';\nimport path from 'node:path';\nimport missing from './missing';\nexport const entry = [a, c, path, missing];\n",
        );
        write_file(
            &root.join("src/a.ts"),
            "import { b } from './b';\nimport { leaf } from './leaf';\nexport const a = [b, leaf];\n",
        );
        write_file(
            &root.join("src/b.ts"),
            "import { a } from './a';\nexport const b = a;\n",
        );
        write_file(
            &root.join("src/c.ts"),
            "import { leaf } from './leaf';\nexport const c = leaf;\n",
        );
        write_file(&root.join("src/leaf.ts"), "export const leaf = 42;\n");
        write_file(
            &root.join("src/exact_allowed.ts"),
            "export const exactAllowed = true;\n",
        );
        write_file(
            &root.join("src/generated/out.ts"),
            "export const generated = true;\n",
        );

        let check_report = stdout_json(
            polint_cmd()
                .current_dir(root)
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        );
        let check_diags = diagnostics_for_rule(&check_report, "local/indexed-graph-and-scope");
        assert_eq!(
            check_diags.len(),
            1,
            "{mode} check report: {check_report:#?}"
        );
        let msg = check_diags[0]["message"].as_str().expect("message");
        assert!(
            msg.contains("in_scope=src/a.ts,src/b.ts,src/c.ts,src/entry.ts,src/leaf.ts"),
            "{mode}: unexpected in_scope: {msg}"
        );
        assert!(
            msg.contains(
                "globs=src/a.ts,src/b.ts,src/c.ts,src/entry.ts,src/exact_allowed.ts,src/leaf.ts"
            ),
            "{mode}: unexpected globs: {msg}"
        );
        assert!(msg.contains("ext=1"), "{mode}: {msg}");
        assert!(msg.contains("entry_out=2"), "{mode}: {msg}");
        assert!(msg.contains("entry_to_a=1"), "{mode}: {msg}");
        assert!(msg.contains("leaf_in=3"), "{mode}: {msg}");
        assert!(msg.contains("pkg_hits=1"), "{mode}: {msg}");
        assert!(
            msg.contains("reachable=src/a.ts,src/c.ts,src/b.ts,src/leaf.ts"),
            "{mode}: unexpected BFS reachability order: {msg}"
        );
        assert!(
            diagnostics_for_rule(&check_report, "review/indexed-changed-files").is_empty(),
            "{mode}: check must not run review rules"
        );
        check_diags_by_mode.insert(mode, check_report["diagnostics"].clone());

        if review_git_available() {
            review_git_init_identity(root);
            let base = review_git_commit_all(root, "base");
            write_file(
                &root.join("src/entry.ts"),
                "import { a } from './a';\nimport { c } from './c';\nimport path from 'node:path';\nimport missing from './missing';\nexport const entry = [a, c, path, missing, 1];\n",
            );
            review_git_commit_all(root, "edit entry");

            let review_report = stdout_json(
                polint_cmd()
                    .current_dir(root)
                    .args(["review", &base, "--format", "json", "--fail-on", "none"])
                    .assert()
                    .success(),
            );
            let review_diags = diagnostics_for_rule(&review_report, "review/indexed-changed-files");
            assert_eq!(
                review_diags.len(),
                1,
                "{mode} review report: {review_report:#?}"
            );
            assert_eq!(
                review_diags[0]["message"].as_str(),
                Some("changed=src/entry.ts ranges=1"),
                "{mode}: unexpected review message"
            );
            assert_eq!(review_diags[0]["range"]["start_line"].as_u64(), Some(5));
            review_diags_by_mode.insert(mode, review_report["diagnostics"].clone());
        }
    }

    assert_eq!(
        check_diags_by_mode["thin"], check_diags_by_mode["embedded"],
        "thin and embedded check diagnostics must match identically"
    );
    if !review_diags_by_mode.is_empty() {
        assert_eq!(
            review_diags_by_mode["thin"], review_diags_by_mode["embedded"],
            "thin and embedded review diagnostics must match identically"
        );
    }
}

#[cfg(all(feature = "lang-go", feature = "lang-typescript"))]
#[test]
fn review_changed_source_sdk_matrix_and_parity_across_thin_and_embedded() {
    if !review_git_available() {
        eprintln!("skipping review changed-source test; `git` not on PATH");
        return;
    }

    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for esc in chars.by_ref() {
                    if esc.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn parse_kv_usize(stderr: &str, key: &str) -> Option<usize> {
        let needle = format!("{key}=");
        stderr.lines().find_map(|line| {
            let (_, rest) = line.split_once(&needle)?;
            let token = rest
                .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';')
                .next()?;
            token.parse::<usize>().ok()
        })
    }

    fn run_traced_json(root: &Path, args: &[&str]) -> (serde_json::Value, String) {
        let output = polint_cmd()
            .current_dir(root)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "polint::kernel=info,polint::thin_host=debug")
            .args(args)
            .output()
            .expect("run polint");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
        assert!(
            output.status.success(),
            "polint {args:?} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let json: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|err| panic!("invalid JSON for {args:?}: {err}\nstdout:\n{stdout}"));
        (json, stderr)
    }

    fn marker_findings(report: &serde_json::Value, rule_id: &str) -> Vec<(String, u64, String)> {
        diagnostics_for_rule(report, rule_id)
            .into_iter()
            .filter(|diag| {
                diag["message"]
                    .as_str()
                    .is_some_and(|msg| msg.starts_with("marker:"))
            })
            .map(|diag| {
                (
                    diag["file"].as_str().unwrap_or_default().to_string(),
                    diag["range"]["start_line"].as_u64().unwrap_or(0),
                    diag["message"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    let rule_source = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/check-by-path",
    description = "Verify SourceFiles::by_path and empty ChangedFiles under check",
    severity = "warn"
)]
fn check_by_path(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    changes: ChangedFiles<'_>,
) -> RuleResult {
    let before_order: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();
    let hit_added = files.by_path("src/added.go").map(|f| f.relative_path.as_str());
    let hit_empty = files.by_path("src/empty.ts").map(|f| f.source.as_ref());
    let miss_unnorm = files.by_path("./src/added.go").is_none();
    let miss_absent = files.by_path("src/missing.go").is_none();
    let after_order: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();
    assert_eq!(before_order, after_order, "by_path must not alter iter() order");
    assert!(changes.is_empty(), "ChangedFiles must be empty under check");
    assert!(changes.source("src/added.go").is_none(), "ChangedFiles::source must be None under check");

    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "src/added.go",
        DiagnosticRange::point(1, 1),
        format!(
            "hit_added={} empty_is_empty_str={} miss_unnorm={} miss_absent={} count={}",
            hit_added.unwrap_or("none"),
            hit_empty == Some(""),
            miss_unnorm,
            miss_absent,
            before_order.len(),
        ),
    ));
    Ok(())
}

#[polint::rule(
    id = "review/narrow-source",
    description = "Inspect changed files via ChangedFiles::source and ChangedFileRef::source",
    severity = "warn",
    kind = "review"
)]
fn review_narrow_source(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    // Unchanged repo files must never be returned via ChangedFiles::source.
    assert!(changes.source("src/unchanged_big.go").is_none());
    assert!(changes.source("./src/added.go").is_none());

    let mut summary_entries = Vec::new();
    let mut anchor: Option<(String, u32)> = None;
    for changed in changes.iter() {
        // Prove ChangedFileRef stays Copy while carrying source lookup access.
        let copied: polint::sdk::facts::ChangedFileRef<'_> = changed;
        let via_ref = copied.source();
        let via_view = changes.source(copied.path());
        assert_eq!(
            via_ref, via_view,
            "ChangedFileRef::source and ChangedFiles::source must match for {}",
            copied.path()
        );
        let tag = match via_ref {
            Some(text) => format!("some:{}", text.len()),
            None => "none".to_string(),
        };
        summary_entries.push(format!("{}={tag}", copied.path()));
        if copied.path() == "src/added.go" {
            let line = copied.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
            anchor = Some((copied.path().to_string(), line));
        }

        if let Some(source) = via_ref {
            for (idx, line) in source.lines().enumerate() {
                if line.contains("MARKER_REVIEW") {
                    ctx.report(Diagnostic::warning(
                        ctx.rule_id(),
                        copied.path().to_string(),
                        DiagnosticRange::point((idx + 1) as u32, 1),
                        format!("marker:{}", line.trim()),
                    ));
                }
            }
        }
    }

    if let Some((file, line)) = anchor {
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            file,
            DiagnosticRange::point(line, 1),
            format!("summary:{}", summary_entries.join(",")),
        ));
    }
    Ok(())
}

#[polint::rule(
    id = "review/full-source",
    description = "Inspect changed files via SourceFiles::by_path for parity",
    severity = "warn",
    kind = "review"
)]
fn review_full_source(
    ctx: &mut RuleCtx<'_>,
    files: SourceFiles<'_>,
    changes: ChangedFiles<'_>,
) -> RuleResult {
    for changed in changes.iter() {
        if changed.is_deleted() {
            continue;
        }
        let Some(file) = files.by_path(changed.path()) else {
            continue;
        };
        assert_eq!(Some(file.source.as_ref()), changed.source());
        for (idx, line) in file.source.lines().enumerate() {
            if line.contains("MARKER_REVIEW") {
                ctx.report(Diagnostic::warning(
                    ctx.rule_id(),
                    changed.path().to_string(),
                    DiagnosticRange::point((idx + 1) as u32, 1),
                    format!("marker:{}", line.trim()),
                ));
            }
        }
    }
    Ok(())
}

#[polint::rule(
    id = "local/check-changed-only",
    description = "Verify check-kind ChangedFiles rule sees empty changeset and zero source text",
    severity = "warn"
)]
fn check_changed_only(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    assert!(changes.is_empty());
    assert!(changes.source("src/added.go").is_none());
    ctx.report(Diagnostic::warning(
        ctx.rule_id(),
        "src/added.go",
        DiagnosticRange::point(1, 1),
        "check-changed-only:empty",
    ));
    Ok(())
}

#[polint::rule(
    id = "review/changed-with-functions",
    description = "Combine ChangedFiles and Functions without SourceFiles",
    severity = "warn",
    kind = "review"
)]
fn review_changed_with_functions(
    ctx: &mut RuleCtx<'_>,
    changes: ChangedFiles<'_>,
    functions: Functions<'_>,
) -> RuleResult {
    let resolved_unchanged = functions
        .iter()
        .any(|f| f.name == "UnchangedBigSentinel" && ctx.file_path(f.file) == "src/unchanged_big.go");
    let empty_is_some_empty = changes.source("src/empty.ts") == Some("");
    let added_present = changes
        .source("src/added.go")
        .is_some_and(|text| text.contains("MARKER_REVIEW added"));
    let unchanged_is_none = changes.source("src/unchanged_big.go").is_none();
    assert!(
        resolved_unchanged && empty_is_some_empty && added_present && unchanged_is_none,
        "unexpected mixed ChangedFiles+Functions view state: resolved={resolved_unchanged} empty={empty_is_some_empty} added={added_present} unchanged_none={unchanged_is_none}"
    );
    if let Some(added) = changes.iter().find(|c| c.path() == "src/added.go") {
        let line = added.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            "src/added.go",
            DiagnosticRange::point(line, 1),
            format!(
                "mixed-fn:resolved={resolved_unchanged},empty={empty_is_some_empty},added={added_present}"
            ),
        ));
    }
    Ok(())
}

#[polint::rule(
    id = "review/changed-with-dataflow",
    description = "Combine ChangedFiles and DataFlow without SourceFiles",
    severity = "warn",
    kind = "review"
)]
fn review_changed_with_dataflow(
    ctx: &mut RuleCtx<'_>,
    changes: ChangedFiles<'_>,
    flow: DataFlow<'_>,
) -> RuleResult {
    let mut query = FlowQuery::new(
        SourcePattern::secret_like(["token"]),
        SinkPattern::logger(),
    );
    query.minimum_precision = PolicyPrecision::Heuristic;
    query.max_paths = 4;
    let flow_hits = flow.forbidden(query).len();

    // Dense FileId table must remain intact on thin snapshots even when a
    // policy RPC view (DataFlow) sets no extra section flag.
    let mut resolved_paths = Vec::new();
    for raw in 0u32..16u32 {
        let path = ctx.file_path(FileId(raw));
        if path == "<unknown>" {
            break;
        }
        resolved_paths.push(path);
    }
    let has_unchanged_meta = resolved_paths
        .iter()
        .any(|path| path == "src/unchanged_big.go");
    let empty_is_some_empty = changes.source("src/empty.ts") == Some("");
    let added_present = changes
        .source("src/added.go")
        .is_some_and(|text| text.contains("MARKER_REVIEW added"));
    let unchanged_is_none = changes.source("src/unchanged_big.go").is_none();
    assert!(
        has_unchanged_meta && empty_is_some_empty && added_present && unchanged_is_none,
        "unexpected ChangedFiles+DataFlow state: paths={resolved_paths:?} empty={empty_is_some_empty} added={added_present} unchanged_none={unchanged_is_none}"
    );
    if let Some(added) = changes.iter().find(|c| c.path() == "src/added.go") {
        let line = added.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
        ctx.report(Diagnostic::warning(
            ctx.rule_id(),
            "src/added.go",
            DiagnosticRange::point(line, 1),
            format!(
                "mixed-df:files={},unchanged_meta={has_unchanged_meta},empty={empty_is_some_empty},flows={flow_hits}",
                resolved_paths.len()
            ),
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![
        check_by_path(),
        check_changed_only(),
        review_narrow_source(),
        review_full_source(),
        review_changed_with_functions(),
        review_changed_with_dataflow(),
    ])
}
"#;

    let mut thin_vs_embedded: std::collections::BTreeMap<
        &str,
        std::collections::BTreeMap<&str, serde_json::Value>,
    > = std::collections::BTreeMap::new();

    for (mode, dep_suffix) in [
        ("thin", r#", default-features = false, features = ["sdk"]"#),
        ("embedded", ""),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let external = tempfile::tempdir().expect("external dir");
        write_file(
            &external.path().join("secret.go"),
            "package secret\n// MARKER_REVIEW external\n",
        );

        write_file(
            &root.join(".polint.toml"),
            r#"
[workspace]
include = ["src/**"]
exclude = ["src/excluded/**"]

[rules]
paths = [".polint/rules"]

[profiles.narrow]
rules = ["review/narrow-source"]
"#,
        );
        write_file(
            &root.join(".polint/rules/Cargo.toml"),
            &format!(
                r#"[package]
name = "polint-rules-review-changed-source-{mode}"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}"{dep_suffix} }}

[workspace]
"#
            ),
        );
        write_file(&root.join(".polint/rules/src/main.rs"), rule_source);

        write_file(
            &root.join("go.mod"),
            "module example.com/reviewtest\n\ngo 1.24\n",
        );
        write_file(&root.join("src/nested/.gitignore"), "*.ts\n");
        write_file(&root.join("src/nested/.ignore"), "!kept.ts\n");

        // Large unchanged file (>64 KiB) proves changed-only mode and thin
        // ChangedFiles snapshots do not stream unrelated repository source text.
        let mut big = String::from("package big\nfunc UnchangedBigSentinel() {}\n");
        for i in 0..2048 {
            big.push_str(&format!(
                "const BigLine{i} = \"padding-payload-for-size-check\"\n"
            ));
        }
        write_file(&root.join("src/unchanged_big.go"), &big);
        write_file(
            &root.join("src/unchanged_unused_ignore.go"),
            "package unchanged\n// polint-ignore-next-line review/narrow-source -- unused\nfunc Clean() {}\n",
        );
        write_file(
            &root.join("src/edited.go"),
            "package edited\n// MARKER_REVIEW off-diff\nfunc Keep() {}\nfunc Target() {}\n",
        );
        write_file(
            &root.join("src/old_name.go"),
            "package renamed\nfunc RenamedHelper() {}\n// MARKER_REVIEW renamed\n",
        );
        write_file(&root.join("src/deleted.go"), "package deleted\n");

        review_git_init_identity(root);
        let base = review_git_commit_all(root, "base");

        // Apply rich set of changes: add, edit (with comment ignore + diff line),
        // rename, delete, empty file, excluded, out-of-scope, unsupported ext,
        // nested .gitignore ignored + .ignore override, and unix symlink escape.
        write_file(
            &root.join("src/added.go"),
            "package added\n// MARKER_REVIEW added\n",
        );
        write_file(
            &root.join("src/edited.go"),
            concat!(
                "package edited\n",
                "// MARKER_REVIEW off-diff\n",
                "func Keep() {}\n",
                "// polint-ignore-next-line review/narrow-source -- accepted\n",
                "// MARKER_REVIEW ignored-line\n",
                "// MARKER_REVIEW changed-line\n",
            ),
        );
        fs::rename(
            root.join("src/old_name.go"),
            root.join("src/renamed_new.go"),
        )
        .expect("rename file");
        fs::remove_file(root.join("src/deleted.go")).expect("delete file");
        write_file(&root.join("src/empty.ts"), "");
        write_file(
            &root.join("src/excluded/skip.go"),
            "package skip\n// MARKER_REVIEW excluded\n",
        );
        write_file(
            &root.join("outside/file.go"),
            "package outside\n// MARKER_REVIEW outside\n",
        );
        write_file(
            &root.join("db/migrations/001.sql"),
            "-- MARKER_REVIEW migration\nCREATE TABLE items(id INT);\n",
        );
        write_file(
            &root.join("src/nested/ignored.ts"),
            "export const ignored = 'MARKER_REVIEW';\n",
        );
        write_file(
            &root.join("src/nested/kept.ts"),
            "export const kept = 'MARKER_REVIEW';\n",
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                external.path().join("secret.go"),
                root.join("src/escape.go"),
            )
            .expect("symlink escape");
        }
        // Force-add gitignored files so both ignored and `.ignore`-whitelisted
        // paths appear in the git diff too.
        review_run_git(root, &["add", "-A"]);
        review_run_git(
            root,
            &["add", "-f", "src/nested/ignored.ts", "src/nested/kept.ts"],
        );
        review_run_git(root, &["commit", "-m", "changes"]);

        let mut mode_records = std::collections::BTreeMap::new();

        // 1. `polint check --format json`, `--stat`, and `--baseline`
        let (check_json, _) =
            run_traced_json(root, &["check", "--format", "json", "--fail-on", "none"]);
        let check_diags = diagnostics_for_rule(&check_json, "local/check-by-path");
        assert_eq!(check_diags.len(), 1, "{mode}: {check_json:#?}");
        let check_msg = check_diags[0]["message"].as_str().expect("check message");
        assert!(
            check_msg.contains("hit_added=src/added.go")
                && check_msg.contains("empty_is_empty_str=true")
                && check_msg.contains("miss_unnorm=true")
                && check_msg.contains("miss_absent=true"),
            "{mode}: unexpected check_by_path message: {check_msg}"
        );
        mode_records.insert("check", check_json["diagnostics"].clone());

        polint_cmd()
            .current_dir(root)
            .args(["check", "--stat", "--fail-on", "none"])
            .assert()
            .success();
        polint_cmd()
            .current_dir(root)
            .args(["baseline", "create"])
            .assert()
            .success();
        let (baseline_json, _) = run_traced_json(
            root,
            &[
                "check",
                "--baseline",
                "--new-only",
                "--format",
                "json",
                "--fail-on",
                "warn",
            ],
        );
        assert!(
            baseline_json["diagnostics"]
                .as_array()
                .is_some_and(|arr| arr.is_empty()),
            "{mode}: --baseline --new-only after baseline create must report 0 new diagnostics: {baseline_json:#?}"
        );
        let _ = fs::remove_file(root.join(".polint/baseline.yaml"));

        // 1b. `polint check --only-rule local/check-changed-only` streams ZERO
        //     source bytes over the thin snapshot wire.
        let (check_changed_json, check_changed_stderr) = run_traced_json(
            root,
            &[
                "check",
                "--only-rule",
                "local/check-changed-only",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert_eq!(
            diagnostics_for_rule(&check_changed_json, "local/check-changed-only").len(),
            1,
            "{mode}: {check_changed_json:#?}"
        );
        if mode == "thin" {
            assert_eq!(
                parse_kv_usize(&check_changed_stderr, "source_files"),
                Some(0),
                "check with ChangedFiles-only rule must stream 0 source files, stderr:\n{check_changed_stderr}"
            );
            assert_eq!(
                parse_kv_usize(&check_changed_stderr, "source_bytes"),
                Some(0),
                "check with ChangedFiles-only rule must stream 0 source bytes, stderr:\n{check_changed_stderr}"
            );
        }
        mode_records.insert(
            "check_changed_only",
            check_changed_json["diagnostics"].clone(),
        );

        // 2. Narrowed ChangedFiles-only review run
        let (narrow_json, narrow_stderr) = run_traced_json(
            root,
            &[
                "review",
                &base,
                "--only-rule",
                "review/narrow-source",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert!(
            narrow_stderr.contains("changed_only=true"),
            "{mode}: expected changed_only=true on narrow review run, stderr:\n{narrow_stderr}"
        );
        if mode == "thin" {
            let source_bytes = parse_kv_usize(&narrow_stderr, "source_bytes")
                .unwrap_or_else(|| panic!("missing source_bytes in stderr:\n{narrow_stderr}"));
            let source_files = parse_kv_usize(&narrow_stderr, "source_files")
                .unwrap_or_else(|| panic!("missing source_files in stderr:\n{narrow_stderr}"));
            assert_eq!(
                source_files, 5,
                "expected exactly 5 eligible changed source files, stderr:\n{narrow_stderr}"
            );
            assert!(
                source_bytes < 4096,
                "changed-only snapshot source_bytes ({source_bytes}) must exclude 64 KiB unchanged file"
            );
        }

        let summary_diag = diagnostics_for_rule(&narrow_json, "review/narrow-source")
            .into_iter()
            .find(|diag| {
                diag["message"]
                    .as_str()
                    .is_some_and(|msg| msg.starts_with("summary:"))
            })
            .unwrap_or_else(|| panic!("{mode}: missing summary diagnostic: {narrow_json:#?}"));
        let summary_msg = summary_diag["message"].as_str().expect("summary message");
        for expected_fragment in [
            "src/added.go=some:",
            "src/edited.go=some:",
            "src/renamed_new.go=some:",
            "src/empty.ts=some:0",
            "src/nested/kept.ts=some:",
            "src/deleted.go=none",
            "src/excluded/skip.go=none",
            "outside/file.go=none",
            "db/migrations/001.sql=none",
            "src/nested/ignored.ts=none",
        ] {
            assert!(
                summary_msg.contains(expected_fragment),
                "{mode}: missing `{expected_fragment}` in `{summary_msg}`"
            );
        }
        #[cfg(unix)]
        assert!(
            summary_msg.contains("src/escape.go=none"),
            "{mode}: symlink escape must resolve to None in `{summary_msg}`"
        );
        mode_records.insert("narrow", narrow_json["diagnostics"].clone());

        // 3. Full SourceFiles review run -> must fall back and match marker findings identically!
        let (full_json, full_stderr) = run_traced_json(
            root,
            &[
                "review",
                &base,
                "--only-rule",
                "review/full-source",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert!(
            full_stderr.contains("changed_only=false"),
            "{mode}: full SourceFiles rule must not use changed-only loader, stderr:\n{full_stderr}"
        );
        if mode == "thin" {
            let full_bytes = parse_kv_usize(&full_stderr, "source_bytes")
                .unwrap_or_else(|| panic!("missing source_bytes in stderr:\n{full_stderr}"));
            assert!(
                full_bytes > 65_536,
                "full discovery source_bytes ({full_bytes}) should include 64 KiB unchanged file"
            );
        }
        // Notice: `src/edited.go` has comment-ignore on `review/narrow-source` (line 5),
        // so compare all non-ignored markers (and verify line 5 is ignored for narrow).
        let narrow_markers = marker_findings(&narrow_json, "review/narrow-source");
        assert!(
            !narrow_markers
                .iter()
                .any(|(_, _, msg)| msg.contains("ignored-line")),
            "{mode}: comment ignore must suppress ignored-line: {narrow_markers:?}"
        );
        assert!(
            !narrow_markers
                .iter()
                .any(|(_, _, msg)| msg.contains("off-diff")),
            "{mode}: diff gate must suppress off-diff line: {narrow_markers:?}"
        );
        let full_markers_without_narrow_ignore: Vec<_> =
            marker_findings(&full_json, "review/full-source")
                .into_iter()
                .filter(|(_, _, msg)| !msg.contains("ignored-line"))
                .collect();
        assert_eq!(
            narrow_markers, full_markers_without_narrow_ignore,
            "{mode}: narrowed ChangedFiles::source findings must match full SourceFiles findings"
        );
        mode_records.insert("full", full_json["diagnostics"].clone());

        // 4. Mixed pack (both narrow + full rules active) MUST fall back to full discovery.
        let (mixed_json, mixed_stderr) = run_traced_json(
            root,
            &["review", &base, "--format", "json", "--fail-on", "none"],
        );
        assert!(
            mixed_stderr.contains("changed_only=false"),
            "{mode}: mixed ChangedFiles+SourceFiles pack must fall back, stderr:\n{mixed_stderr}"
        );
        assert_eq!(
            marker_findings(&mixed_json, "review/narrow-source"),
            narrow_markers,
            "{mode}: mixed run narrow markers must stay identical"
        );

        // 4b. Mixed `ChangedFiles` + `Functions` (no `SourceFiles`): resolves
        //     `ctx.file_path(func.file)` for unchanged files while streaming ZERO
        //     unchanged source bytes and returning `Some("")` for empty changed file.
        let (mixed_fn_json, mixed_fn_stderr) = run_traced_json(
            root,
            &[
                "review",
                &base,
                "--only-rule",
                "review/changed-with-functions",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert!(
            mixed_fn_stderr.contains("changed_only=false"),
            "{mode}: ChangedFiles+Functions must run full discovery, stderr:\n{mixed_fn_stderr}"
        );
        if mode == "thin" {
            let source_files = parse_kv_usize(&mixed_fn_stderr, "source_files")
                .unwrap_or_else(|| panic!("missing source_files in stderr:\n{mixed_fn_stderr}"));
            let source_bytes = parse_kv_usize(&mixed_fn_stderr, "source_bytes")
                .unwrap_or_else(|| panic!("missing source_bytes in stderr:\n{mixed_fn_stderr}"));
            assert_eq!(source_files, 5);
            assert!(
                source_bytes < 4096,
                "ChangedFiles+Functions snapshot must omit 64 KiB unchanged file (got {source_bytes})"
            );
        }
        assert_eq!(
            diagnostics_for_rule(&mixed_fn_json, "review/changed-with-functions").len(),
            1,
            "{mode}: {mixed_fn_json:#?}"
        );
        mode_records.insert("mixed_functions", mixed_fn_json["diagnostics"].clone());

        // 4c. Mixed `ChangedFiles` + `DataFlow` (RPC policy view that sets no
        //     extra section flag): dense FileId metadata resolves every file
        //     including unchanged files while streaming ZERO unchanged source bytes.
        let (mixed_df_json, mixed_df_stderr) = run_traced_json(
            root,
            &[
                "review",
                &base,
                "--only-rule",
                "review/changed-with-dataflow",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert!(
            mixed_df_stderr.contains("changed_only=false"),
            "{mode}: ChangedFiles+DataFlow must run full discovery, stderr:\n{mixed_df_stderr}"
        );
        if mode == "thin" {
            let source_files = parse_kv_usize(&mixed_df_stderr, "source_files")
                .unwrap_or_else(|| panic!("missing source_files in stderr:\n{mixed_df_stderr}"));
            let source_bytes = parse_kv_usize(&mixed_df_stderr, "source_bytes")
                .unwrap_or_else(|| panic!("missing source_bytes in stderr:\n{mixed_df_stderr}"));
            assert_eq!(source_files, 5);
            assert!(
                source_bytes < 4096,
                "ChangedFiles+DataFlow snapshot must omit 64 KiB unchanged file (got {source_bytes})"
            );
        }
        assert_eq!(
            diagnostics_for_rule(&mixed_df_json, "review/changed-with-dataflow").len(),
            1,
            "{mode}: {mixed_df_json:#?}"
        );
        mode_records.insert("mixed_dataflow", mixed_df_json["diagnostics"].clone());

        // 5. `--whole-file` keeps the off-diff marker on `src/edited.go`.
        let (whole_json, whole_stderr) = run_traced_json(
            root,
            &[
                "review",
                &base,
                "--only-rule",
                "review/narrow-source",
                "--whole-file",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert!(
            whole_stderr.contains("changed_only=true"),
            "{mode}: --whole-file should still allow changed-only loading, stderr:\n{whole_stderr}"
        );
        let whole_markers = marker_findings(&whole_json, "review/narrow-source");
        assert!(
            whole_markers
                .iter()
                .any(|(file, _, msg)| file == "src/edited.go" && msg.contains("off-diff")),
            "{mode}: --whole-file must keep off-diff finding on changed file: {whole_markers:?}"
        );
        mode_records.insert("whole_file", whole_json["diagnostics"].clone());

        // 6. `--no-diff-gate` MUST fall back to full discovery and report unchanged ignore health.
        let (nodiff_json, nodiff_stderr) = run_traced_json(
            root,
            &[
                "review",
                &base,
                "--only-rule",
                "review/narrow-source",
                "--no-diff-gate",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert!(
            nodiff_stderr.contains("changed_only=false"),
            "{mode}: --no-diff-gate must fall back to full discovery, stderr:\n{nodiff_stderr}"
        );
        if mode == "thin" {
            let nodiff_files = parse_kv_usize(&nodiff_stderr, "source_files")
                .unwrap_or_else(|| panic!("missing source_files in stderr:\n{nodiff_stderr}"));
            let nodiff_bytes = parse_kv_usize(&nodiff_stderr, "source_bytes")
                .unwrap_or_else(|| panic!("missing source_bytes in stderr:\n{nodiff_stderr}"));
            assert_eq!(nodiff_files, 5);
            assert!(
                nodiff_bytes < 4096,
                "--no-diff-gate on ChangedFiles-only pack must still omit 64 KiB unchanged file (got {nodiff_bytes})"
            );
        }
        assert!(
            diagnostics_for_rule(&nodiff_json, "polint/unused-ignore")
                .into_iter()
                .any(|diag| diag["file"].as_str() == Some("src/unchanged_unused_ignore.go")),
            "{mode}: --no-diff-gate must preserve unchanged-file ignore health: {nodiff_json:#?}"
        );
        mode_records.insert("no_diff_gate", nodiff_json["diagnostics"].clone());

        // 7. Empty diff (`HEAD`): eligible narrow rule performs ZERO walk and ZERO source reads;
        //    ineligible full rule STILL walks the repository!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            struct RestorePermissions(PathBuf);
            impl Drop for RestorePermissions {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }

            let restricted = root.join("src/unrelated_restricted");
            write_file(&restricted.join("secret.go"), "package restricted\n");
            fs::set_permissions(&restricted, fs::Permissions::from_mode(0o000)).expect("chmod 000");
            let _restore = RestorePermissions(restricted.clone());

            let (empty_narrow_json, empty_narrow_stderr) = run_traced_json(
                root,
                &[
                    "review",
                    "HEAD",
                    "--only-rule",
                    "review/narrow-source",
                    "--format",
                    "json",
                    "--fail-on",
                    "none",
                ],
            );
            assert!(
                empty_narrow_stderr.contains("changed_only=true"),
                "{mode}: empty diff narrow rule must use changed-only path, stderr:\n{empty_narrow_stderr}"
            );
            assert!(
                empty_narrow_json["diagnostics"]
                    .as_array()
                    .is_some_and(|arr| arr.is_empty()),
                "{mode}: empty diff narrow rule should emit 0 diagnostics: {empty_narrow_json:#?}"
            );
            if mode == "thin" {
                assert_eq!(
                    parse_kv_usize(&empty_narrow_stderr, "source_files"),
                    Some(0)
                );
                assert_eq!(
                    parse_kv_usize(&empty_narrow_stderr, "source_bytes"),
                    Some(0)
                );
            }

            if fs::read_dir(&restricted).is_err() {
                let full_empty_output = polint_cmd()
                    .current_dir(root)
                    .env("NO_COLOR", "1")
                    .env("RUST_LOG", "polint::kernel=info")
                    .args([
                        "review",
                        "HEAD",
                        "--only-rule",
                        "review/full-source",
                        "--format",
                        "json",
                        "--fail-on",
                        "none",
                    ])
                    .output()
                    .expect("run full-source on empty diff");
                let full_empty_stderr =
                    strip_ansi(&String::from_utf8_lossy(&full_empty_output.stderr));
                assert!(
                    !full_empty_output.status.success(),
                    "{mode}: SourceFiles rule on empty diff must still walk repo and hit restricted dir"
                );
                assert!(
                    full_empty_stderr.contains("changed_only=false"),
                    "{mode}: SourceFiles rule on empty diff must report changed_only=false, stderr:\n{full_empty_stderr}"
                );
            }
            drop(_restore);
            let _ = fs::remove_dir_all(&restricted);
        }

        // 8. Oversized changed file (>16 MiB) emits polint/capability load diagnostic and yields None.
        let huge = root.join("src/huge.go");
        {
            use std::io::Write;
            let mut file = fs::File::create(&huge).expect("create huge file");
            file.write_all(b"package huge\n")
                .expect("write huge header");
            let chunk = [b'a'; 64 * 1024];
            for _ in 0..256 {
                file.write_all(&chunk).expect("write huge chunk");
            }
            file.write_all(b"\n").expect("write huge trailer");
        }
        write_file(
            &root.join("src/added.go"),
            "package added\n// MARKER_REVIEW added-v2\n",
        );
        review_run_git(root, &["add", "src/huge.go", "src/added.go"]);
        review_run_git(root, &["commit", "-m", "oversized"]);
        let (huge_json, huge_stderr) = run_traced_json(
            root,
            &[
                "review",
                "HEAD~1",
                "--profile",
                "narrow",
                "--format",
                "json",
                "--fail-on",
                "none",
            ],
        );
        assert!(
            huge_stderr.contains("changed_only=true"),
            "{mode}: oversized changed file run should stay on changed-only path, stderr:\n{huge_stderr}"
        );
        assert!(
            diagnostics_for_rule(&huge_json, "polint/capability")
                .into_iter()
                .any(|diag| diag["file"].as_str() == Some("src/huge.go")),
            "{mode}: oversized changed file must emit polint/capability diagnostic: {huge_json:#?}"
        );
        let huge_summary = diagnostics_for_rule(&huge_json, "review/narrow-source")
            .into_iter()
            .find(|diag| {
                diag["message"]
                    .as_str()
                    .is_some_and(|msg| msg.starts_with("summary:"))
            })
            .expect("summary diag with huge file")["message"]
            .as_str()
            .expect("summary text");
        assert!(
            huge_summary.contains("src/huge.go=none")
                && huge_summary.contains("src/added.go=some:"),
            "{mode}: oversized file must yield None while sibling loads: {huge_summary}"
        );
        mode_records.insert("huge", huge_json["diagnostics"].clone());

        thin_vs_embedded.insert(mode, mode_records);
    }

    assert_eq!(
        thin_vs_embedded["thin"], thin_vs_embedded["embedded"],
        "thin and embedded diagnostics must match identically across every scenario"
    );
}

#[cfg(feature = "lang-go")]
#[test]
fn review_changed_source_multipack_and_path_contexts_fall_back_cleanly() {
    if !review_git_available() {
        eprintln!("skipping review multipack fallback test; `git` not on PATH");
        return;
    }

    let polint_path = repo_root()
        .join("crates/polint")
        .to_string_lossy()
        .replace('\\', "/");

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules-a", ".polint/rules-b"]
"#,
    );

    for (dir_name, pkg_name, rule_id, needle) in [
        (
            "rules-a",
            "polint-rules-multipack-changed-a",
            "review/pack-a",
            "PACK_A_HIT",
        ),
        (
            "rules-b",
            "polint-rules-multipack-changed-b",
            "review/pack-b",
            "PACK_B_HIT",
        ),
    ] {
        write_file(
            &root.join(format!(".polint/{dir_name}/Cargo.toml")),
            &format!(
                r#"[package]
name = "{pkg_name}"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
polint = {{ path = "{polint_path}", default-features = false, features = ["sdk"] }}

[workspace]
"#
            ),
        );
        write_file(
            &root.join(format!(".polint/{dir_name}/src/main.rs")),
            &format!(
                r#"use std::process::ExitCode;
use polint::sdk::prelude::*;

#[polint::rule(
    id = "{rule_id}",
    description = "Inspect changed source in multipack",
    severity = "warn",
    kind = "review"
)]
fn check_changed(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {{
    for changed in changes.iter() {{
        assert_eq!(changed.source(), changes.source(changed.path()));
        if let Some(source) = changed.source() {{
            for (idx, line) in source.lines().enumerate() {{
                if line.contains("{needle}") {{
                    ctx.report(Diagnostic::warning(
                        ctx.rule_id(),
                        changed.path().to_string(),
                        DiagnosticRange::point((idx + 1) as u32, 1),
                        format!("hit:{{}}", line.trim()),
                    ));
                }}
            }}
        }}
    }}
    Ok(())
}}

fn main() -> ExitCode {{
    polint::runner::run_cli(vec![check_changed()])
}}
"#
            ),
        );
    }

    write_file(&root.join("src/a.go"), "package a\nfunc Base() {}\n");
    let mut big = String::from("package big\n");
    for i in 0..2048 {
        big.push_str(&format!(
            "const BigLine{i} = \"padding-payload-for-size-check\"\n"
        ));
    }
    write_file(&root.join("src/unchanged_big.go"), &big);
    review_git_init_identity(root);
    let base = review_git_commit_all(root, "base");

    write_file(
        &root.join("src/a.go"),
        concat!(
            "package a\n",
            "// PACK_A_HIT active\n",
            "// polint-ignore-next-line review/pack-b -- waived\n",
            "// PACK_B_HIT suppressed\n",
        ),
    );
    review_git_commit_all(root, "edit");

    let parse_kv_usize = |stderr: &str, key: &str| -> Vec<usize> {
        let needle = format!("{key}=");
        stderr
            .lines()
            .filter_map(|line| {
                let (_, rest) = line.split_once(&needle)?;
                let token = rest
                    .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';')
                    .next()?;
                token.parse::<usize>().ok()
            })
            .collect()
    };

    let output = polint_cmd()
        .current_dir(root)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "polint::kernel=info,polint::thin_host=debug")
        .args(["review", &base, "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run multipack review");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "multipack review failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("changed_only=false") && !stderr.contains("changed_only=true"),
        "multipack review must fall back to full discovery, stderr:\n{stderr}"
    );
    let mp_files = parse_kv_usize(&stderr, "source_files");
    let mp_bytes = parse_kv_usize(&stderr, "source_bytes");
    assert_eq!(
        mp_files,
        vec![1, 1],
        "multipack thin snapshots must stream only the 1 changed file per pack, stderr:\n{stderr}"
    );
    assert!(
        mp_bytes.iter().all(|&b| b > 0 && b < 1024),
        "multipack thin snapshots must omit 64 KiB unchanged file ({mp_bytes:?}), stderr:\n{stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("parse json");
    assert_eq!(diagnostics_for_rule(&report, "review/pack-a").len(), 1);
    assert!(
        diagnostics_for_rule(&report, "review/pack-b").is_empty(),
        "multipack comment ignore must suppress pack-b diagnostic: {report:#?}"
    );

    // Single pack with `[path_contexts]` must also fall back while still serving changed source
    // without streaming unrelated source bytes over the snapshot wire.
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules-a"]

[[path_contexts.pairs]]
name = "src-pair"
left_before_ctx = "src/"
left_after_ctx = ".go"
right_before_ctx = "src/"
right_after_ctx = "_test.go"
"#,
    );
    let pc_output = polint_cmd()
        .current_dir(root)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "polint::kernel=info,polint::thin_host=debug")
        .args(["review", &base, "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run path_contexts review");
    let pc_stdout = String::from_utf8_lossy(&pc_output.stdout).into_owned();
    let pc_stderr = String::from_utf8_lossy(&pc_output.stderr).into_owned();
    assert!(
        pc_output.status.success(),
        "path_contexts review failed:\nstdout:\n{pc_stdout}\nstderr:\n{pc_stderr}"
    );
    assert!(
        pc_stderr.contains("changed_only=false"),
        "path_contexts review must fall back to full discovery, stderr:\n{pc_stderr}"
    );
    assert_eq!(
        parse_kv_usize(&pc_stderr, "source_files"),
        vec![1],
        "path_contexts fallback thin snapshot must stream only the 1 changed file, stderr:\n{pc_stderr}"
    );
    let pc_bytes = parse_kv_usize(&pc_stderr, "source_bytes");
    assert!(
        pc_bytes.len() == 1 && pc_bytes[0] > 0 && pc_bytes[0] < 1024,
        "path_contexts fallback thin snapshot must omit 64 KiB unchanged file ({pc_bytes:?}), stderr:\n{pc_stderr}"
    );
    let pc_report: serde_json::Value = serde_json::from_str(&pc_stdout).expect("parse json");
    assert_eq!(diagnostics_for_rule(&pc_report, "review/pack-a").len(), 1);
}

#[test]
fn ts_entry_selection_mixed_go_ts_cli_check_uses_public_sdk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["**/*"]
exclude = ["**/node_modules/**", "**/generated/**"]

[rules]
paths = [".polint/rules"]

[languages.ts]
entries = ["src/entry.mjs"]
loader = "node"
"#,
    );
    write_file(
        &root.join("package.json"),
        r#"{"name":"mixed-cli-app","type":"module"}"#,
    );
    write_file(
        &root.join("node_modules/dual/package.json"),
        r#"{"name":"dual","exports":{".":{"node":"./esm.mjs","default":"./fallback.mjs"}}}"#,
    );
    write_file(
        &root.join("node_modules/dual/esm.mjs"),
        "export function target() { return 1; }\n",
    );
    write_file(
        &root.join("node_modules/dual/fallback.mjs"),
        "export function target() { return 2; }\n",
    );
    write_file(
        &root.join("cmd/main.go"),
        "package main\n\nfunc main() {}\n",
    );
    write_file(
        &root.join("generated/blocked.mjs"),
        "export function blocked() { return 0; }\n",
    );
    write_file(
        &root.join("src/unreachable.mjs"),
        "export function unreachableFn() { return 0; }\n",
    );
    write_file(
        &root.join("src/entry.mjs"),
        "import { target } from 'dual';\n\
         import { blocked } from '../generated/blocked.mjs';\n\
         export function run(dyn) { import(dyn); return target() + blocked(); }\n",
    );
    write_phase41_rule_pack(
        root,
        r#"use std::process::ExitCode;
use polint::runner;
mod rule;
fn main() -> ExitCode {
    runner::run_cli(vec![rule::report_selected_surface()])
}
"#,
        r#"use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/report-selected-surface",
    description = "Reports loaded files and resolved cross-package calls",
    severity = "warn"
)]
pub(crate) fn report_selected_surface(
    ctx: &mut RuleCtx<'_>,
    sources: SourceFiles<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    for file in sources.iter() {
        ctx.report(
            Diagnostic::warning(
                ctx.rule_id(),
                file.relative_path.as_str(),
                DiagnosticRange::point(1, 1),
                format!("loaded {}", file.relative_path),
            )
            .with_evidence("kind", "source"),
        );
    }
    for edge in graph.edges() {
        let CallGraphCallee::Function(callee_id) = edge.callee else {
            continue;
        };
        let (Some(caller), Some(callee)) = (
            functions.iter().find(|f| f.id == edge.caller),
            functions.iter().find(|f| f.id == callee_id),
        ) else {
            continue;
        };
        ctx.report(
            Diagnostic::warning(
                ctx.rule_id(),
                ctx.file_path(caller.file),
                caller.span.diagnostic_range(),
                format!("{} -> {}", caller.name, callee.name),
            )
            .with_evidence("kind", "edge")
            .with_evidence("callee_file", ctx.file_path(callee.file)),
        );
    }
    Ok(())
}
"#,
    );

    let output = polint_cmd()
        .current_dir(root)
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .success();
    let report = stdout_json(output);

    let rule_diags = diagnostics_for_rule(&report, "local/report-selected-surface");
    let mut loaded_files: Vec<String> = rule_diags
        .iter()
        .filter(|d| diagnostic_has_evidence(d, "kind", "source"))
        .filter_map(|d| d["file"].as_str().map(str::to_string))
        .collect();
    loaded_files.sort();
    assert_eq!(
        loaded_files,
        vec![
            "cmd/main.go".to_string(),
            "node_modules/dual/esm.mjs".to_string(),
            "src/entry.mjs".to_string(),
        ],
        "CLI check must preserve Go discovery, select reachable TS/JS entry + dep, and exclude unreachable/blocked TS files; full report: {report}"
    );

    assert!(
        rule_diags.iter().any(|d| {
            d["file"] == "src/entry.mjs"
                && d["message"] == "run -> target"
                && diagnostic_has_evidence(d, "callee_file", "node_modules/dual/esm.mjs")
        }),
        "CLI check must serve cross-package CallGraph edge through public SDK; full report: {report}"
    );

    let scope_diags = diagnostics_for_rule(&report, "polint/scope");
    assert!(
        scope_diags.iter().any(|d| {
            d["file"] == "generated/blocked.mjs"
                && diagnostic_has_evidence(d, "selection_filter", "workspace_exclude")
        }),
        "CLI check must emit polint/scope diagnostic for workspace-excluded selected TS file; scope diags: {scope_diags:?}"
    );
    assert!(
        scope_diags.iter().any(|d| {
            d["file"] == "src/entry.mjs"
                && diagnostic_has_evidence(d, "selection_issue", "dynamic_expression")
        }),
        "CLI check must emit polint/scope diagnostic for open selection issue; scope diags: {scope_diags:?}"
    );
}
