use super::*;

const EDGE_RULE: &str = r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Trace app edges", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, graph: CallGraph<'_>, functions: Functions<'_>) -> RuleResult {
    for edge in graph.edges() {
        let target = match edge.callee {
            CallGraphCallee::External(name) => name,
            CallGraphCallee::Function(id) => functions.iter().find(|f| f.id == id).map_or("?", |f| f.name.as_str()),
            _ => "symbol",
        };
        ctx.report(Diagnostic::info(ctx.rule_id(), ctx.file_path(edge.file),
            edge.span.diagnostic_range(), format!("{target} {:?} {:?}", edge.precision, edge.algorithm)));
    }
    Ok(())
}
"#;

fn edges(source: &str, extra: &[(&str, &str)]) -> Vec<String> {
    check_rule(source, extra, EDGE_RULE)
}

fn check_report(source: &str, extra: &[(&str, &str)], rule: &str) -> serde_json::Value {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
[rules]
paths = [".polint/rules"]
"#,
    );
    write_file(&root.join("src/main.tsx"), source);
    for &(file, contents) in extra {
        write_file(&root.join("src").join(file), contents);
    }
    write_phase41_rule_pack(
        root,
        r#"mod rule;
fn main() -> std::process::ExitCode { polint::runner::run_cli(vec![rule::boundary()]) }
"#,
        rule,
    );
    stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    )
}

/// The rules of the documentation, on a small app of React, React Query, React Router
/// and the OAIZ client.
#[test]
fn an_app_can_ask_where_its_data_comes_from_and_goes() {
    let documentation = include_str!("../../../../docs/facts/data-flow.md");
    let (_, rules) = documentation
        .split_once("Three questions a rule of an app can ask:\n\n```rust\n")
        .unwrap();
    let (rules, _) = rules.split_once("```").unwrap();
    let (_, edge_rule) = EDGE_RULE.split_once("\n\n").unwrap();
    let rules = format!("{rules}\n{edge_rule}");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
[rules]
paths = [".polint/rules"]
"#,
    );
    let app = r#"import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useSearchParams } from "react-router-dom";
import { createClient } from "@oaiz/sdk";

const client = createClient({ app: "kitchen", database: "main" });

async function recipes() {
  const { data } = await client.from("recipes").select("title, site");
  console.log("recipes", data);
  return { rows: data ?? [], home: "/recipes" };
}

function Recipe({ title, site }: { title: string; site: string }) {
  return <li><a href={site}>{title}</a></li>;
}

export function Recipes() {
  const list = useQuery({ queryKey: ["recipes"], queryFn: recipes });
  return <ul>{list.data?.rows.map((row) => <Recipe key={row.title} title={row.title} site={row.site} />)}</ul>;
}

export function Home() {
  const list = useQuery({ queryKey: ["recipes"], queryFn: recipes });
  return <a href={list.data?.home}>All recipes</a>;
}

export function Add() {
  const [params] = useSearchParams();
  const [title, setTitle] = useState("");
  const save = async () => {
    await client.from("recipes").insert({ title, book: "mine" });
    await client.from("visits").insert({ from: params.get("from") });
  };
  return <form onSubmit={save}>
    <input value={title} onChange={(event) => setTitle(event.target.value)} />
  </form>;
}
"#;
    write_file(&root.join("src/main.tsx"), app);
    write_phase41_rule_pack(
        root,
        r#"mod rule;
fn main() -> std::process::ExitCode {
    polint::runner::run_cli(vec![
        rule::outside_data_in_page(), rule::data_leaves(), rule::outside_data_written(),
        rule::boundary(),
    ])
}
"#,
        &rules,
    );
    let json = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let lines = |rule: &str| {
        let mut lines: Vec<_> = diagnostics_for_rule(&json, rule)
            .iter()
            .map(|found| {
                let line = found["range"]["start_line"].as_u64().unwrap() as usize;
                app.lines().nth(line - 1).unwrap().trim().to_owned()
            })
            .collect();
        lines.sort();
        lines
    };
    assert_eq!(
        lines("local/outside-data-in-page"),
        ["return <li><a href={site}>{title}</a></li>;"]
    );
    assert_eq!(
        lines("local/data-leaves-the-app"),
        [r#"console.log("recipes", data);"#]
    );
    assert_eq!(
        lines("local/outside-data-written"),
        [
            r#"await client.from("recipes").insert({ title, book: "mine" });"#,
            r#"await client.from("visits").insert({ from: params.get("from") });"#
        ]
    );
    // The call graph is the one a pack without these rules gets.
    let mut beside: Vec<_> = diagnostics_for_rule(&json, "local/boundary")
        .iter()
        .map(|found| found["message"].as_str().unwrap().to_owned())
        .collect();
    beside.sort();
    assert_eq!(beside, edges(app, &[]));
    assert!(!beside.iter().any(|edge| edge.contains("#query")));
}

fn check_rule(source: &str, extra: &[(&str, &str)], rule: &str) -> Vec<String> {
    let json = check_report(source, extra, rule);
    let mut messages: Vec<_> = diagnostics_for_rule(&json, "local/boundary")
        .into_iter()
        .map(|d| d["message"].as_str().unwrap().to_owned())
        .collect();
    messages.sort();
    messages
}

#[test]
fn jsx_handler_imports_resolve_local_modules_before_package_models() {
    for specifier in ["react", "./local"] {
        for (load, expected) in [
            (
                format!("require('{specifier}')"),
                "useEffect Exact PointsTo",
            ),
            (
                format!("(await import('{specifier}'))"),
                "useEffect Conservative PointsTo",
            ),
        ] {
            let source = format!(
                "function cb() {{}} export function App() {{return <><button onClick={{async()=>{load}.useEffect(cb)}}/></>}}"
            );
            let calls = edges(
                &source,
                &[
                    (
                        "../tsconfig.json",
                        r#"{"compilerOptions":{"baseUrl":".","paths":{"react":["./src/local.ts"]}}}"#,
                    ),
                    ("local.ts", "export function useEffect(cb) { return 1 }"),
                ],
            );
            assert!(
                calls.iter().any(|edge| edge == expected),
                "{source} {calls:?}"
            );
            assert!(
                !calls
                    .iter()
                    .any(|edge| edge.starts_with("react#") || edge.starts_with("cb ")),
                "{source} {calls:?}"
            );
        }
    }
}

#[test]
fn unlowered_local_modules_do_not_select_framework_models() {
    for (prelude, method) in [
        ("import {useEffect} from 'react';", "useEffect"),
        ("", "require('react').useEffect"),
        ("", "(await import('react')).useEffect"),
    ] {
        let source = format!(
            "{prelude} function cb() {{}} export function App() {{return <button onClick={{async()=>{method}(cb)}}/>}}"
        );
        let calls = edges(
            &source,
            &[
                (
                    "../tsconfig.json",
                    r#"{"compilerOptions":{"baseUrl":".","paths":{"react":["./src/local.ts"]}}}"#,
                ),
                (
                    "local.ts",
                    "export function useEffect(cb) { return 1 } class C { accessor x = 1 }",
                ),
            ],
        );
        assert!(
            calls
                .iter()
                .any(|edge| edge.ends_with("Conservative Model")),
            "{source} {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|edge| edge.starts_with("react#") || edge.starts_with("cb ")),
            "{source} {calls:?}"
        );
    }
}

#[test]
fn package_edges_use_the_export_name_and_respect_lexical_shadowing() {
    let calls = edges(
        r#"import foo, { "default.run" as quoted } from "a";
import { run as start } from "@scope/pkg/tools";
import * as other from "b";
import { bad } from "@/local";
import type { Foo } from "types";
export function go() { foo(); foo.run(); quoted(); start?.(); other.run(); bad(); require("c")(); require("c").default(); require("c").default.run(); require("c").run(); }
export function shadow(start: () => void) { start(); }
"#,
        &[],
    );
    let external: Vec<_> = calls
        .iter()
        .filter(|s| s.contains('#'))
        .map(String::as_str)
        .collect();
    assert_eq!(
        external,
        [
            "@scope/pkg/tools#run Conservative Syntactic",
            "a#default Conservative Syntactic",
            "a#default%2Erun Conservative Syntactic",
            "a#default.run Conservative Syntactic",
            "b#run Conservative Syntactic",
            "c#default Conservative Syntactic",
            "c#default.default Conservative Syntactic",
            "c#default.default.run Conservative Syntactic",
            "c#run Conservative Syntactic"
        ]
    );
}

#[test]
fn sdk_client_methods_follow_the_factory_across_modules() {
    let calls = edges(
        r#"import { api } from "./client";
export function write() {
    api.from("items"); api.rpc("save"); api.auth.getUser(); api.events.publish({});
}
export function other(api: any) { api.from("items"); }
"#,
        &[(
            "client.ts",
            r#"import { createClient as make } from "@oaiz/sdk";
export const api = make({});"#,
        )],
    );
    let external: Vec<_> = calls
        .iter()
        .filter(|s| s.contains('#'))
        .map(String::as_str)
        .collect();
    assert_eq!(
        external,
        [
            "@oaiz/sdk#client.auth.getUser Conservative Model",
            "@oaiz/sdk#client.events.publish Conservative Model",
            "@oaiz/sdk#client.from Conservative Model",
            "@oaiz/sdk#client.rpc Conservative Model",
            "@oaiz/sdk#createClient Conservative Syntactic"
        ]
    );
}

#[test]
fn package_member_writes_keep_local_and_external_candidates_separate_by_receiver() {
    let calls = edges(
        r#"import {createClient} from "@oaiz/sdk";
import {obj} from "pkg";
import {obj as other} from "other";
function local() {} function auth() {} function assigned() {} function nested() {} function common() {}
export function run() {
    obj.f = local; obj.f(); other.f();
    const c = createClient({}), d = createClient({});
    c.auth.getUser = auth; c.auth.getUser(); d.auth.getUser();
    const e = createClient({}); Object.assign(e.auth, {getUser:assigned}); e.auth.getUser();
    const g = createClient({}); g.auth = {getUser:nested}; g.auth.getUser();
    const mod = require("lib"); mod.f = common; mod.f();
}"#,
        &[],
    );
    for target in ["local", "auth", "assigned", "nested", "common"] {
        let local = calls
            .iter()
            .filter(|s| s.starts_with(&format!("{target} ")))
            .collect::<Vec<_>>();
        assert_eq!(
            local,
            [&format!("{target} Conservative PointsTo")],
            "{calls:?}"
        );
    }
    for label in ["pkg#obj.f", "other#obj.f", "lib#f"] {
        assert!(
            calls.contains(&format!("{label} Conservative Syntactic")),
            "{calls:?}"
        );
    }
    assert_eq!(
        calls
            .iter()
            .filter(|s| s.as_str() == "@oaiz/sdk#client.auth.getUser Conservative Model")
            .count(),
        4,
        "{calls:?}"
    );
}

#[test]
fn package_member_writes_cannot_establish_a_guard() {
    let outcomes = guard_results(
        r#"import {obj, save} from "pkg";
function localGuard() {}
export function run() { obj.f = localGuard; const {f} = obj; f(); save(); }"#,
    );
    assert_eq!(outcomes, ["03 Unknown"]);
}

#[test]
fn react_hooks_and_jsx_events_schedule_callbacks_conservatively() {
    let calls = edges(
        r#"import React from "react";
import { useMemo as memo, useCallback } from "react";
function ready() {}
function getValue() { return 1; }
function save() {}
export function App() {
    React.useEffect(ready, []);
    memo(getValue, []);
    const click = useCallback(save, []);
    return <><button onClick={click} title={ready} /><button onClick={() => fetch("/")} /></>;
}
"#,
        &[],
    );
    assert!(
        calls[0].starts_with("<polint:anonymous:") && calls[0].ends_with(" Conservative Model"),
        "{calls:?}"
    );
    assert_eq!(
        &calls[1..],
        [
            "getValue Conservative Model",
            "platform#fetch Conservative Model",
            "react#default.useEffect Conservative Syntactic",
            "react#useCallback Conservative Syntactic",
            "react#useMemo Conservative Syntactic",
            "ready Conservative Model",
            "save Conservative Model",
        ]
    );
}

#[test]
fn commonjs_default_members_keep_package_names_and_callback_models() {
    let calls = edges(
        r#"const axios = require("axios").default;
const hooks = require("react").default;
function read() { axios.get("/items"); }
function save() {}
function unused() {}
export function App() {
    hooks.useEffect(read, []);
    const cb = require("react").default.useCallback(save, []);
    cb();
    require("react").default.useCallback(unused, []);
}
"#,
        &[],
    );
    assert_eq!(
        calls,
        [
            "axios#default.default.get Conservative Syntactic",
            "react#default.default.useCallback Conservative Syntactic",
            "react#default.default.useCallback Conservative Syntactic",
            "react#default.default.useEffect Conservative Syntactic",
            "read Conservative Model",
            "save Conservative PointsTo",
        ]
    );
}

#[test]
fn query_and_mutation_callbacks_come_from_their_options() {
    let calls = edges(
        r#"import { useQuery, useMutation } from "@tanstack/react-query";
function load() {}
function save() {}
export function App() {
    const options = {queryFn: load};
    useQuery(options); useMutation({mutationFn: save});
}
"#,
        &[],
    );
    assert_eq!(
        calls,
        [
            "@tanstack/react-query#useMutation Conservative Syntactic",
            "@tanstack/react-query#useQuery Conservative Syntactic",
            "load Conservative Model",
            "save Conservative Model"
        ]
    );
}

#[test]
fn router_reaches_route_elements_and_loaders() {
    let calls = edges(
        r#"import { createBrowserRouter, Route } from "react-router-dom";
function Page() { return <div/>; }
function load() {}
export function routes() {
    createBrowserRouter([{children:[{children:[{element:<Page/>, loader:load}]}]}]);
    return <Route loader={load} element={<Page/>} />;
}
"#,
        &[],
    );
    assert_eq!(
        calls,
        [
            "Page Conservative Model",
            "Page Conservative Model",
            "load Conservative Model",
            "load Conservative Model",
            "react-router-dom#Route Conservative Syntactic",
            "react-router-dom#createBrowserRouter Conservative Syntactic"
        ]
    );
}

#[test]
fn fetch_is_a_platform_edge_only_for_the_global_binding() {
    let calls = edges(
        r#"export function request() { fetch("/"); }
export function shadow(fetch: any, other: any) { fetch("/"); other.fetch("/"); }
"#,
        &[],
    );
    let external: Vec<_> = calls
        .iter()
        .filter(|s| s.contains('#'))
        .map(String::as_str)
        .collect();
    assert_eq!(external, ["platform#fetch Conservative Model"]);
}

#[test]
fn callbacks_imported_from_packages_keep_the_scheduling_tier() {
    let calls = edges(
        r#"import { load, save } from "actions";
import { useEffect } from "react";
import { useQuery } from "@tanstack/react-query";
export function App() {
    useEffect(load, []);
    useQuery({ queryFn: load });
    setTimeout(save, 0);
    return <button onClick={save} />;
}
"#,
        &[],
    );
    assert_eq!(
        calls,
        [
            "@tanstack/react-query#useQuery Conservative Syntactic",
            "actions#load Conservative Model",
            "actions#load Conservative Model",
            "actions#save Conservative Model",
            "actions#save Conservative Model",
            "react#useEffect Conservative Syntactic"
        ]
    );
}

#[test]
fn direct_and_scheduled_calls_keep_both_roles_for_the_same_import() {
    let calls = edges(
        r#"import { useEffect } from "react";
export function App() {
    const alias = useEffect;
    useEffect(alias, []);
    useEffect(useEffect, []);
}
"#,
        &[],
    );
    assert_eq!(
        calls,
        [
            "react#useEffect Conservative Model",
            "react#useEffect Conservative Model",
            "react#useEffect Conservative Syntactic",
            "react#useEffect Conservative Syntactic",
        ]
    );
}

#[test]
fn an_open_package_binding_is_neither_a_guard_proof_nor_an_exact_hit() {
    let report = check_report(
        r#"import { guard } from "auth-pkg";
import { dangerous } from "some-pkg";
export function root() { guard(); dangerous(); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check open package calls", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, calls: Calls<'_>, control: ControlFlow<'_>) -> RuleResult {
    let mut reach = ReachQuery::new(EventPattern::call("dangerous"));
    reach.roots = vec![EventPattern::call("root")];
    reach.minimum_precision = PolicyPrecision::Exact;
    for hit in calls.forbidden_reachable(reach) {
        ctx.report(hit.diagnostic(ctx.rule_id(), "reach"));
    }
    for precision in [PolicyPrecision::Conservative, PolicyPrecision::Syntax, PolicyPrecision::SetupAware, PolicyPrecision::Exact] {
        let mut query = ReachQuery::new(EventPattern::call("some-pkg#dangerous"));
        query.roots = vec![EventPattern::call("root")];
        query.minimum_precision = precision;
        for hit in calls.forbidden_reachable(query) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("label {precision:?}")));
        }
    }
    let guard = GuardQuery::new(EventPattern::call("dangerous"), GuardPattern::call_any(["guard"]));
    for hit in control.guard_outcomes(guard) {
        ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(), format!("{:?}", hit.outcome())));
    }
    Ok(())
}
"#,
    );
    let hits = diagnostics_for_rule(&report, "local/boundary");
    assert_eq!(hits.len(), 3, "{hits:?}");
    assert!(hits.iter().any(|d| d["message"] == "label Conservative"));
    assert!(hits.iter().any(|d| d["message"] == "Unknown"));
    let reach = hits.iter().find(|d| d["message"] == "reach").unwrap();
    assert!(diagnostic_has_evidence(reach, "policy_status", "unknown"));
    assert!(diagnostic_has_evidence(reach, "call_status", "unresolved"));
}

#[test]
fn reachability_keeps_the_weakest_precision_and_each_call_hop() {
    let report = check_report(
        r#"import { useCallback, useEffect } from "react";
function dangerous() {}
const callIt = dangerous;
function body() { callIt(); }
export function scheduled() { useEffect(body, []); }
export function memoizedOnly() { useCallback(body, []); }
export function memoizedCalled() { const cb = useCallback(body, []); cb(); }
export function direct() { body(); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Trace reachable calls", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, calls: Calls<'_>) -> RuleResult {
    for root in ["scheduled", "memoizedOnly", "memoizedCalled", "direct"] {
        let mut query = ReachQuery::new(EventPattern::call("dangerous"));
        query.roots = vec![EventPattern::call(root)];
        for hit in calls.forbidden_reachable(query.clone()) {
            ctx.report(hit.diagnostic(ctx.rule_id(), root));
        }
        query.minimum_precision = PolicyPrecision::Exact;
        for hit in calls.forbidden_reachable(query) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("exact {root}")));
        }
    }
    Ok(())
}
"#,
    );
    let hits = diagnostics_for_rule(&report, "local/boundary");
    assert_eq!(hits.len(), 4, "{hits:?}");
    assert!(
        hits.iter()
            .all(|d| !d["message"].as_str().unwrap().contains("memoizedOnly")),
        "discarded useCallback must not reach dangerous: {hits:?}"
    );
    for (message, status, precision, first) in [
        ("scheduled", "heuristic", "conservative", "Conservative"),
        (
            "memoizedCalled",
            "heuristic",
            "conservative",
            "Conservative",
        ),
        ("direct", "exact", "exact", "Exact"),
        ("exact direct", "exact", "exact", "Exact"),
    ] {
        let hit = hits.iter().find(|d| d["message"] == message).unwrap();
        assert!(diagnostic_has_evidence(hit, "policy_status", status));
        assert!(diagnostic_has_evidence(hit, "policy_precision", precision));
        assert!(diagnostic_has_evidence(hit, "call_precision", "exact"));
        let evidence = &hit["evidence_v1"];
        assert_eq!(evidence["bundle"]["precision"], first);
        let edges = evidence["paths"][0]["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0]["precision"], first);
        assert_eq!(edges[1]["precision"], "Exact");
    }
}

#[test]
fn reachability_limits_count_distinct_results_before_marking_truncation() {
    let report = check_report(
        r#"import { useEffect } from "react";
export function twoSites() {
    useEffect(useEffect, []);
    const alias = useEffect; useEffect(alias, []);
}
export function oneSite() { useEffect(useEffect, []); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Limit reachable paths", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, calls: Calls<'_>) -> RuleResult {
    for (root, limit) in [("twoSites", 1), ("twoSites", 2), ("twoSites", 20), ("oneSite", 1)] {
        let mut query = ReachQuery::new(EventPattern::call("react#useEffect"));
        query.roots = vec![EventPattern::call(root)];
        query.max_paths = limit;
        for (index, hit) in calls.forbidden_reachable(query).into_iter().enumerate() {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("{root} {limit} {index}")));
        }
    }
    Ok(())
}
"#,
    );
    let hits = diagnostics_for_rule(&report, "local/boundary");
    assert_eq!(hits.len(), 6);
    for query in ["twoSites 1 ", "twoSites 2 ", "twoSites 20 ", "oneSite 1 "] {
        let mut lines = Vec::new();
        for hit in hits
            .iter()
            .filter(|hit| hit["message"].as_str().unwrap().starts_with(query))
        {
            lines.push(hit["range"]["start_line"].as_u64().unwrap());
            let truncated = query == "twoSites 1 ";
            assert_eq!(
                diagnostic_has_evidence(hit, "budget", "reach_query_budget"),
                truncated
            );
            assert_eq!(
                diagnostic_has_evidence(hit, "policy_status", "budget_exceeded"),
                truncated
            );
        }
        lines.sort_unstable();
        // The bounded search uses stable edge identities, not source order.
        match query {
            "twoSites 1 " => assert!(matches!(lines.as_slice(), [3] | [4])),
            "oneSite 1 " => assert_eq!(lines, [6]),
            _ => assert_eq!(lines, [3, 4]),
        }
    }
}

#[test]
fn a_direct_guard_cannot_prove_coverage_for_a_matching_scheduled_role() {
    let report = check_report(
        r#"import { useEffect } from "react";
function localGuard() {}
function body() {}
export function both() { localGuard(); useEffect(useEffect, []); }
export function alias() { localGuard(); const cb = useEffect; useEffect(cb, []); }
export function neither() { useEffect(useEffect, []); }
export function guarded() { localGuard(); useEffect(body, []); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check direct and scheduled roles", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut query = GuardQuery::new(EventPattern::call("react#useEffect"), GuardPattern::call_any(["localGuard"]));
    query.report_unknown_coverage = true;
    for result in control.guard_outcomes(query.clone()) {
        let msg = format!("{} {:?}", result.range().start_line, result.outcome());
        let diagnostic = result.diagnostic(ctx.rule_id(), msg.clone()).unwrap_or_else(||
            Diagnostic::info(ctx.rule_id(), result.file(), result.range(), msg));
        ctx.report(diagnostic);
    }
    for hit in control.missing_guard(query) {
        ctx.report(hit.diagnostic(ctx.rule_id(), "missing"));
    }
    Ok(())
}
"#,
    );
    let hits = diagnostics_for_rule(&report, "local/boundary");
    let mut outcomes: Vec<_> = hits
        .iter()
        .filter_map(|hit| {
            let message = hit["message"].as_str()?;
            (message != "missing").then_some(message)
        })
        .collect();
    outcomes.sort_unstable();
    assert_eq!(
        outcomes,
        ["4 Unknown", "5 Unknown", "6 Violation", "7 Covered"]
    );
    for line in [4, 5] {
        let both: Vec<_> = hits
            .iter()
            .filter(|hit| hit["range"]["start_line"] == line)
            .collect();
        assert_eq!(both.len(), 2);
        assert!(both.iter().all(|hit| diagnostic_has_evidence(
            hit,
            "dominance_evidence",
            "scheduled_callback"
        )));
    }
}

#[test]
fn scheduled_callbacks_do_not_prove_guards_or_cleanup_and_aliases_remain_matchable() {
    let calls = check_rule(
        r#"import { save as write } from "pkg";
import { useEffect } from "react";
import { release } from "locks";
function authorize() {}
export function App() {
    useEffect(authorize, []);
    write();
    useEffect(release, []);
}
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check control policies", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, events: Events<'_>, control: ControlFlow<'_>, graph: CallGraph<'_>) -> RuleResult {
    for name in ["write", "pkg#save"] {
        for event in events.matching(EventPattern::call(name)) {
            if event.precision() == PolicyPrecision::Conservative {
                ctx.report(event.diagnostic(ctx.rule_id(), name));
            }
        }
    }
    let guard = GuardQuery::new(EventPattern::call("pkg#save"), GuardPattern::call_any(["authorize"]));
    for result in control.guard_outcomes(guard) {
        if let Some(d) = result.diagnostic(ctx.rule_id(), "unprotected") {
            ctx.report(d);
        }
    }
    let cleanup = LifecycleQuery::new(EventPattern::call("pkg#save"), EventPattern::call("locks#release"));
    for result in control.missing_cleanup(cleanup) {
        ctx.report(result.diagnostic(ctx.rule_id(), "not released"));
    }
    for edge in graph.edges().filter(|e| e.algorithm == CallEdgeAlgorithm::Model) {
        ctx.report(Diagnostic::info(ctx.rule_id(), ctx.file_path(edge.file),
            edge.span.diagnostic_range(), "scheduled"));
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "not released",
            "pkg#save",
            "scheduled",
            "scheduled",
            "unprotected",
            "write"
        ]
    );
}

#[test]
fn control_proofs_distinguish_alternatives_and_scheduled_operations_from_ordered_calls() {
    let calls = check_rule(
        r#"import { authorize, write, begin, release, save, ignore } from "pkg";
import { useEffect } from "react";
export function one(flag: boolean) {
    const action = flag ? authorize : write;
    action();
    const resource = flag ? begin : release;
    resource();
}
export function uncertain(flag: boolean) {
    const check = flag ? authorize : ignore;
    check();
    write();
}
export function later() { useEffect(save, []); useEffect(begin, []); }
function localGuard() {}
export function first() { try { localGuard(); } catch {} save(); }
export function decl(p) { try { const { a } = p; localGuard(); } catch {} save(); }
export function assign(p) { let a; try { [a] = p; localGuard(); } catch {} save(); }
export function cleanup(p) { begin(); try { const [x] = p; release(); } catch {} }
export function rhs(p) { let a; try { ({ a } = (localGuard(), p)); } catch {} save(); }
export function fallback(p) { const { a = localGuard() } = p; save(); }
function fail(): never { throw new Error(); }
export function heritage() { try { class C extends fail() {} localGuard(); } catch {} save(); }
export function field() { try { class C { static x = fail(); } localGuard(); } catch {} save(); }
export function block() { try { const C = class { static { fail(); } }; localGuard(); } catch {} save(); }
export function instance() { try { class C { x = fail(); } localGuard(); } catch {} save(); }
export function staticCleanup() { begin(); try { class C { static { fail(); } } release(); } catch {} }
export function ctor() { try { class C { constructor(@fail() x: string) {} } localGuard(); } catch {} save(); }
export function method() { try { class C { m(@fail() x: string) {} } localGuard(); } catch {} save(); }
export function rest() { try { class C { m(@fail() ...xs: string[]) {} } localGuard(); } catch {} save(); }
export function defaults() { try { class C { m(x = fail()) {} } localGuard(); } catch {} save(); }
export function order() { try { class C { constructor(@localGuard() x: string) {} m(@fail() y: string) {} } } catch {} save(); }
export function legacyFirst() { try { @localGuard() class C { @fail() m() {} } } catch {} save(); }
export function standardFirst() { try { @fail() class C { @localGuard() m() {} } } catch {} save(); }
export function staticFirst() { try { @localGuard() class C { static x = fail(); } } catch {} save(); }
export function onlyFactory() { try { @localGuard() class C {} } catch {} save(); }
export function noCatch() { @localGuard() class C { @save() m() {} } }
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check alternatives", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for (op, guard) in [("pkg#write", "pkg#authorize"), ("pkg#save", "localGuard")] {
        let query = GuardQuery::new(EventPattern::call(op), GuardPattern::call_any([guard]));
        for result in control.guard_outcomes(query) {
            ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(),
                format!("{op} {:02} {:?}", result.range().start_line, result.outcome())));
        }
    }
    let mut cleanup = LifecycleQuery::new(EventPattern::call("pkg#begin"), EventPattern::call("pkg#release"));
    cleanup.report_unknown_coverage = true;
    for result in control.missing_cleanup(cleanup) {
        ctx.report(result.diagnostic(ctx.rule_id(), format!("cleanup {:?}", result.status())));
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "cleanup Heuristic",
            "cleanup Heuristic",
            "cleanup Heuristic",
            "cleanup Unknown",
            "pkg#save 14 Unknown",
            "pkg#save 16 Covered",
            "pkg#save 17 Violation",
            "pkg#save 18 Violation",
            "pkg#save 20 Covered",
            "pkg#save 21 Violation",
            "pkg#save 23 Violation",
            "pkg#save 24 Violation",
            "pkg#save 25 Violation",
            "pkg#save 26 Covered",
            "pkg#save 28 Violation",
            "pkg#save 29 Violation",
            "pkg#save 30 Violation",
            "pkg#save 31 Covered",
            "pkg#save 32 Violation",
            "pkg#save 33 Violation",
            "pkg#save 34 Violation",
            "pkg#save 35 Violation",
            "pkg#save 36 Covered",
            "pkg#save 37 Violation",
            "pkg#write 05 Violation",
            "pkg#write 12 Unknown",
        ]
    );
}

#[test]
fn decorated_constructors_are_open_through_aliases_and_imports() {
    let calls = edges(
        r#"import { Imported } from "./dep";
function replace() { return class Replacement {} }
@replace
class Original { constructor() {} }
class Plain { constructor() {} }
const alias = Original;
const importedAlias = Imported;
export function run() {
    const markup = <div />;
    new Original();
    new alias();
    new Imported();
    new importedAlias();
    new Plain();
}
"#,
        &[(
            "dep.ts",
            r#"function replace() { return class Replacement {} }
@replace
export class Imported { constructor() {} }"#,
        )],
    );
    let constructors: Vec<_> = calls
        .iter()
        .filter(|edge| !edge.starts_with("symbol "))
        .map(String::as_str)
        .collect();
    assert_eq!(
        constructors,
        [
            "Imported Conservative PointsTo",
            "Imported Conservative PointsTo",
            "Original Conservative PointsTo",
            "Original Conservative PointsTo",
            "Plain Exact PointsTo",
        ]
    );
}

fn guard_results(source: &str) -> Vec<String> {
    check_rule(
        source,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check guard arguments", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let query = GuardQuery::new(EventPattern::call("pkg#save"), GuardPattern::call_any(["localGuard"]));
    for result in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(),
            format!("{:02} {:?}", result.range().start_line, result.outcome())));
    }
    Ok(())
}
"#,
    )
}

#[test]
fn receiver_and_property_access_fail_at_their_evaluation_points() {
    let calls = guard_results(
        r#"import { save } from "pkg";
function localGuard(x: unknown): any { return x; }
class Base {}
class Heritage extends Base { constructor() { try { class D extends localGuard(this) {} } catch {} save(); super(); } }
class Key extends Base { constructor() { try { class D { [localGuard(this)]() {} } } catch {} save(); super(); } }
class After extends Base { constructor() { super(); try { localGuard(this); } catch {} save(); } }
class Plain { constructor() { try { localGuard(this); } catch {} save(); } }
class Arrow extends Base { constructor() { (() => { try { localGuard(this); } catch {} save(); })(); super(); } }
class Conditional extends Base { constructor(skip) { if (!skip) super(); try { localGuard(this); } catch {} save(); } }
export function assign(o) { try { o.p = localGuard(1); } catch {} save(); }
export function literal(o) { try { o["p"] = localGuard(1); } catch {} save(); }
export function compound(o) { try { o.p += localGuard(1); } catch {} save(); }
export function nested(o) { try { o.p.x = localGuard(1); } catch {} save(); }
export function write(o) { try { o.p = 1; localGuard(1); } catch {} save(); }
export function key(o) { try { o[x] = localGuard(1); let x; } catch {} save(); }
export function jsx() { try { const el = <Later x={localGuard(1)} />; } catch {} save(); const Later = () => null; }
export function spread(props) { try { const el = <div {...props} x={localGuard(1)} />; } catch {} save(); }
export class Brand { #p; test() { try { #p in null; localGuard(1); } catch {} save(); } }
"#,
    );
    assert_eq!(
        calls,
        [
            "04 Violation",
            "05 Violation",
            "06 Covered",
            "07 Covered",
            "08 Violation",
            "09 Violation",
            "10 Covered",
            "11 Covered",
            "12 Violation",
            "13 Violation",
            "14 Violation",
            "15 Violation",
            "16 Violation",
            "17 Violation",
            "18 Violation",
        ]
    );
}

#[test]
fn computed_assignment_keys_follow_the_source_and_earlier_reads() {
    let source = r#"import { save } from "pkg";
function localGuard(x: unknown) {}
export function key() { let x; ({[localGuard(1)]:x}={}); save(); }
export function nullish() { let x; try { ({[localGuard(1)]:x}=null); } catch {} save(); }
export function earlier() { let x; try { ({x,[localGuard(1)]:x}={get x(){throw 1}}); } catch {} save(); }
"#;
    assert_eq!(
        guard_results(source),
        ["03 Covered", "04 Violation", "05 Violation"]
    );
}

#[test]
fn nested_assignment_destinations_run_in_order_and_defaults_are_conditional() {
    let source = r#"import { save } from "pkg";
function localGuard() {}
export function key() { let x,y; ({a:{[localGuard()]:x},[save()]:y}={a:{}}); }
export function outer() { let x,y; ({[localGuard()]:y,a:{[save()]:x}}={a:{}}); }
export function array() { let x,y; ([{[localGuard()]:x},{[save()]:y}]=[{},{}]); }
export function fallback() { let x,y; ({a:x=localGuard(),[save()]:y}={}); }
export function skipped() { let x,y; ({x=localGuard(),[save()]:y}={x:1}); }
export function nested() { let x,y; ({a:{[save()]:x}=localGuard()}={a:{}}); }
export function member() { let x={},y; ({a:x[localGuard()],[save()]:y}={}); }
"#;
    assert_eq!(
        guard_results(source),
        [
            "03 Covered",
            "04 Covered",
            "05 Covered",
            "06 Violation",
            "07 Violation",
            "08 Violation",
            "09 Covered"
        ]
    );
    let calls = edges(source, &[]);
    assert_eq!(
        calls
            .iter()
            .filter(|edge| edge.as_str() == "localGuard Exact PointsTo")
            .count(),
        7,
        "{calls:?}"
    );
}

#[test]
fn argument_evaluation_can_throw_before_a_guard_starts() {
    let calls = guard_results(
        r#"import { save } from "pkg";
function localGuard(x: unknown) {}
export function baseArg() { try { class C extends localGuard(x) {} } catch {} save(); const x = 1; }
export function keyArg() { try { class C { [localGuard(x)]() {} } } catch {} save(); let x = 1; }
export function shadow(x: number) { try { localGuard(x); const x = 1; } catch {} save(); }
export function hoisted() { try { localGuard(x); } catch {} save(); var x = 1; }
export function initialized() { const x = 1; try { localGuard(x); } catch {} save(); }
export function missing() { try { localGuard(noSuchBinding); } catch {} save(); }
export function typeofMissing() { try { localGuard(typeof noSuchBinding); } catch {} save(); }
export function selfReference() { try { const x = localGuard(x); } catch {} save(); }
export function writeBase() { try { class C extends localGuard(x = 1) {} let x; } catch {} save(); }
export function writeKey() { try { class C { [localGuard(x = 1)]() {} } let x; } catch {} save(); }
export function mutable() { let x; try { localGuard(x = 1); } catch {} save(); }
export function immutable() { const x = 0; try { localGuard(x = 1); } catch {} save(); }
export function rhsFirst() { try { x = localGuard(1); let x; } catch {} save(); }
export function readFirst() { try { x += localGuard(1); let x; } catch {} save(); }
export function skipped(k) { switch(k) { case 0: let x = 1; break; case 1: try { class C extends localGuard(x) {} } catch {} save(); } }
export function sameCase(k) { switch(k) { case 0: let x = 1; try { localGuard(x); } catch {} save(); } }
export function early() { run(); const x = 1; function run() { try { localGuard(x); } catch {} save(); } }
function deco() { throw new Error(); }
export function group() { try { class C { @deco m(@localGuard(1) x: string) {} } } catch {} save(); }
export function forOf() { try { for (let x of localGuard(x)) {} } catch {} save(); }
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Violation",
            "04 Violation",
            "05 Violation",
            "06 Covered",
            "07 Covered",
            "08 Violation",
            "09 Covered",
            "10 Violation",
            "11 Violation",
            "12 Violation",
            "13 Covered",
            "14 Violation",
            "15 Covered",
            "16 Violation",
            "17 Violation",
            "18 Covered",
            "19 Violation",
            "21 Covered",
            "22 Violation",
        ]
    );
}

#[test]
fn class_decorator_and_computed_key_callbacks_own_their_calls() {
    let calls = check_rule(
        r#"function dangerous() { return "danger"; }
function inject(_factory: () => string) { return () => {}; }
export class C {
  constructor(@inject(() => dangerous()) x: string) {}
  method(@inject(() => dangerous()) x: string) {}
}
export function main() { new C("ok").method("ok"); }
export function direct() { dangerous(); }
@inject(() => dangerous()) class More {
  @inject(() => dangerous()) m() {}
  @inject(() => dangerous()) field;
  [inject(() => dangerous())]() {}
  static [inject(() => dangerous())];
}
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Trace decorator closures", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, calls: Calls<'_>, graph: CallGraph<'_>, functions: Functions<'_>) -> RuleResult {
    for root in ["main", "direct"] {
        let mut query = ReachQuery::new(EventPattern::call("dangerous"));
        query.roots = vec![EventPattern::call(root)];
        query.minimum_precision = PolicyPrecision::Exact;
        for hit in calls.forbidden_reachable(query) {
            ctx.report(hit.diagnostic(ctx.rule_id(), root));
        }
    }
    for edge in graph.edges() {
        if let CallGraphCallee::Function(id) = edge.callee
            && functions.iter().any(|f| f.id == id && f.name == "dangerous")
        {
            let caller = functions.iter().find(|f| f.id == edge.caller).unwrap();
            let range = edge.span.diagnostic_range();
            let line = range.start_line;
            ctx.report(Diagnostic::info(ctx.rule_id(), ctx.file_path(edge.file), range,
                format!("{line} {}", caller.name)));
        }
    }
    Ok(())
}
"#,
    );
    assert_eq!(calls.len(), 9, "{calls:?}");
    assert!(calls.iter().any(|c| c == "direct"));
    assert!(calls.iter().any(|c| c == "8 direct"));
    for line in ["4 ", "5 ", "9 ", "10 ", "11 ", "12 ", "13 "] {
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with(line) && c.contains("<polint:anonymous:")),
            "{calls:?}"
        );
    }
}

#[test]
fn jsx_callback_spread_reads_mutated_array_slots() {
    let calls = edges(
        r#"function good() { return 1; }
function bad() { return 2; }
function invoke(f) { return f(); }
export function App() {
    const args = [good];
    const alias = args;
    alias[0] = bad;
    return <button onClick={() => invoke(...args)} />;
}
"#,
        &[],
    );
    for target in ["good", "bad"] {
        assert!(
            calls
                .iter()
                .any(|c| c == &format!("{target} Heuristic PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{target} Exact")))
        );
    }
}

#[test]
fn jsx_keys_can_run_after_other_props_and_children() {
    let calls = guard_results(
        r#"import { save } from "pkg";
function localGuard() { return "key"; }
export function App() { return <button onClick={() => <div key={localGuard()} title={save()} />} />; }
export function Child() { return <div key={localGuard()}>{save()}</div>; }
export function Other() { return <div title={localGuard()} key={save()} />; }
export function Plain() { return <div title={localGuard()}>{save()}</div>; }
export function Text() { const e = <div key={localGuard()}>text</div>; save(); return e; }
export function Literal() { const e = <div key={localGuard()} title="t"/>; save(); return e; }
export function Both(other) { const e = <div key={localGuard()} title={other()}/>; save(); return e; }
export function Prop(other) { const e = <div key={other()} title={localGuard()}/>; save(); return e; }
export function Throws(other) { try { const e = <div key={localGuard()} title={other()}/>; } catch {} save(); }
export function Conditional(b) { const e = <div key={b && localGuard()}>t</div>; save(); return e; }
export function Nested() { const e = <div key={1}><b key={localGuard()}>t</b></div>; save(); return e; }
export function Spread(x) { return <div {...x} key={localGuard()} title={save()}/>; }
export function Inline() { return <div {...{a:1}} key={localGuard()} title={save()}/>; }
export function InlineChild() { return <div {...{a:1}} key={localGuard()}>{save()}</div>; }
export function NestedSpread(x) { return <div {...{...x}} key={localGuard()} title={save()}/>; }
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Violation",
            "04 Violation",
            "05 Covered",
            "06 Covered",
            "07 Covered",
            "08 Covered",
            "09 Covered",
            "10 Covered",
            "11 Violation",
            "12 Violation",
            "13 Covered",
            "14 Covered",
            "15 Violation",
            "16 Violation",
            "17 Covered"
        ]
    );
}

#[test]
fn non_equality_null_operations_can_throw_before_a_guard_or_cleanup() {
    let calls = guard_results(
        r#"import { save } from "pkg";
function localGuard(x) {}
export function right(x) { try { if (x > null) return; localGuard(x) } catch {} save(x) }
export function left(x) { try { if (null < x) return; localGuard(x) } catch {} save(x) }
export function instance(x) { try { if (x instanceof null) return; localGuard(x) } catch {} save(x) }
"#,
    );
    assert_eq!(calls, ["03 Violation", "04 Violation", "05 Violation"]);
    assert_eq!(
        cleanup_lines(
            r#"function begin() {} function release() {}
export function run(x) { try { try { begin() } catch {} if (x > null) {} release() } catch {} }
"#
        ),
        [2]
    );
}

#[test]
fn abrupt_iteration_can_throw_while_closing_before_cleanup() {
    let lines = cleanup_lines(
        r#"function begin() {} function release() {}
function* it(){try{yield 1}finally{throw 0}}
export function leave(){try{for(const x of it()){try{begin()}catch{} break}release()}catch{}}
export async function asyncLeave(){try{for await(const x of it()){try{begin()}catch{} break}release()}catch{}}
export function outer(){try{outer:do{for(const x of it()){try{begin()}catch{} continue outer}}while(false);release()}catch{}}
export function closed(){try{for(const x of it()){try{begin();break}finally{release()}}}catch{}}
export function nested(){try{for(const x of it()){try{begin()}catch{} do{break}while(false);release()}}catch{}}
export function uncaught(){for(const x of it()){try{begin()}catch{} break}release()}
export async function asyncUncaught(){for await(const x of it()){try{begin()}catch{} break}release()}
export function uncaughtOuter(){outer:do{for(const x of it()){try{begin()}catch{} continue outer}}while(false);release()}
export function beforeClose(){for(const x of it()){try{begin()}finally{release()}break}}
"#,
    );
    assert_eq!(lines, [3, 4, 5, 8, 9, 10]);
}

#[test]
fn uncaught_implicit_exceptions_can_bypass_cleanup() {
    let lines = cleanup_lines(
        r#"function begin() {} function release() {}
function* it(){yield 1;throw Error("boom")}
export function advance(){for(const x of it()){try{begin()}catch{}}release()}
export function binary(){try{begin()}catch{}if(1 instanceof null){} release()}
export async function reject(){try{begin()}catch{}await Promise.reject();release()}
export function property(){try{begin()}catch{}const x=null;x.f;release()}
export function direct(){try{begin()}catch{}release()}
export async function protectedAwait(){try{begin();await Promise.reject()}finally{release()}}
export function protectedNext(){try{for(const x of it()){begin()}}finally{release()}}
"#,
    );
    assert_eq!(lines, [3, 4, 5, 6]);
}

#[test]
fn uncaught_binding_class_and_call_failures_skip_later_cleanup() {
    let lines = cleanup_lines(
        r#"function begin() {} function release() {} function fail(){throw 1}
export function early(){try{begin()}catch{}void x;let x;release()}
export function missing(){begin();void absent;release()}
export function write(){const x=1;begin();x=2;release()}
export function call(){begin();fail();release()}
export function invoke(){const f=0;begin();f();release()}
export function staticBlock(){begin();class C{static{throw 1}}release()}
export function initializer(){begin();const C=class{static x=absent};release()}
export function App(){return <button onClick={()=>{begin();void x;let x;release()}}/>}
export class Child extends Object { constructor(){begin();void this;super();release()} }
export function after(){const x=1;begin();void x;release()}
export function safe(){begin();typeof absent;release()}
export function caught(){begin();try{fail()}catch{}release()}
export function protectedCall(){begin();try{fail()}finally{release()}}
export function direct(){begin();release()}
export function nullable(flag){const done=flag?release:null;begin();done()}
export function construct(){begin();new (class{constructor(){throw 1}})();release()}
export function localClass(){const T=class{constructor(){throw 1}};begin();new T();release()}
export function inCatch(){begin();try{throw 1}catch{fail()}release()}
export function inFinally(){try{begin()}finally{fail();release()}}
export function factory(){const el=<div x={begin()} key={Symbol()} onClick={()=>{}}/>;release()}
"#,
    );
    assert_eq!(lines, [2, 3, 4, 5, 6, 7, 8, 9, 10, 16, 17, 18, 19, 20, 21]);
}

#[test]
fn a_possible_helper_exception_does_not_hide_an_explicit_cleanup_bypass() {
    let report = check_report(
        r#"function begin(){} function release(){} function helper(){}
export function possible(){begin();helper();release()}
export function bypass(flag){begin();helper();if(flag)return;release()}
export function protectedCall(){begin();try{helper()}finally{release()}}
export function indirect(flag){const done=flag?release:null;begin();done()}
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check cleanup", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for unknown in [false, true] {
        let mut query = LifecycleQuery::new(EventPattern::call("begin"), EventPattern::call("release"));
        query.report_unknown_coverage = unknown;
        for result in control.missing_cleanup(query) {
            ctx.report(result.diagnostic(ctx.rule_id(), format!("{unknown} {:?}", result.status())));
        }
    }
    Ok(())
}
"#,
    );
    let mut calls = diagnostics_for_rule(&report, "local/boundary")
        .into_iter()
        .map(|hit| {
            (
                hit["range"]["start_line"].as_u64().unwrap(),
                hit["message"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    calls.sort_unstable();
    assert_eq!(
        calls,
        [
            (2, "true Unknown"),
            (3, "false Heuristic"),
            (3, "true Heuristic"),
            (5, "true Unknown")
        ]
    );
}

#[test]
fn jsx_cleanup_must_run_in_both_evaluation_orders() {
    let lines = cleanup_lines(
        r#"function begin() {}
function release() { return "key"; }
export function Before() { begin(); return <div key={release()} title="t"/>; }
export function Nested() { begin(); return <div key={1}><b key={release()}>text</b></div>; }
export function After() { return <div key={begin()} title={release()}/>; }
export function Conditional(b) { begin(); return <div key={b && release()}>text</div>; }
export function Throws(other) { begin(); try { return <div key={release()} title={other()}/>; } catch {} }
function fresh() {}
export function Alias() { return <button onClick={()=>{const o={"\0symbol":release};Object.defineProperty(o,"\0symbol",{value:fresh});begin();o["\0symbol"]()}}/> }
export function Distinct() { return <button onClick={()=>{const o={"\0symbol":release};Object.defineProperty(o,Symbol.iterator,{value:fresh});begin();o["\0symbol"]()}}/> }
export function Inherited() { return <button onClick={()=>{const a=[release,fresh],k="a",q=Object.create({get [k](){return this.x}});q.x=a;q.a.reverse();begin();a[0]()}}/> }
export function Copied() { return <button onClick={()=>{const a=[release,fresh],k="a",{...r}={[k]:{get(){return this.x}}},q=Object.create(Object.create(null,r));q.x=a;q.a.reverse();begin();a[0]()}}/> }
export function Readonly() { return <button onClick={()=>{const o=Object.create(Object.create(null,{f:{value:fresh}}));o.f=release;begin();o.f()}}/> }
export function InlineSpread() { return <div {...{a:1}} key={begin()} title={release()}/>; }
export function BothOrders() { return <div title={begin()} key={release()}/>; }
export function Captured() { return <button onClick={()=>{const o={"\0symbol":release};Object.defineProperty(o,Symbol.iterator,{value:fresh});const done=o["\0symbol"];begin();done()}}/> }
export function Protected() { begin(); try { return <div/> } finally {release()} }
"#,
    );
    // Even an intrinsic tag can fail during factory lookup before the
    // first prop runs. A property read after acquisition can also throw.
    // Capturing the method avoids that read, but its callable targets
    // alone cannot establish that the saved value must be callable.
    assert_eq!(lines, [3, 4, 5, 6, 7, 9, 10, 11, 12, 13, 14, 16]);
}

fn cleanup_lines(source: &str) -> Vec<u64> {
    let report = check_report(
        source,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check cleanup", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut query = LifecycleQuery::new(EventPattern::call("begin"), EventPattern::call("release"));
    query.report_unknown_coverage = true;
    for result in control.missing_cleanup(query) {
        ctx.report(result.diagnostic(ctx.rule_id(), "missing cleanup"));
    }
    Ok(())
}
"#,
    );
    diagnostics_for_rule(&report, "local/boundary")
        .into_iter()
        .map(|hit| hit["range"]["start_line"].as_u64().unwrap())
        .collect()
}

#[test]
fn jsx_schedules_modeled_components_as_well_as_package_imports() {
    let calls = check_rule(
        r#"import { Button } from "components";
import { createClient } from "@oaiz/sdk";
function guard() {}
export function App() {
    const Fetch = fetch;
    const client = createClient({});
    guard();
    return <><Fetch/><Button/><client.auth.getUser/></>;
}
export function Direct() { guard(); fetch("/"); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check component scheduling", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for target in ["components#Button", "platform#fetch", "@oaiz/sdk#client.auth.getUser"] {
        let query = GuardQuery::new(EventPattern::call(target), GuardPattern::call_any(["guard"]));
        for result in control.guard_outcomes(query) {
            ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(),
                format!("{target} {:?}", result.outcome())));
        }
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "@oaiz/sdk#client.auth.getUser Unknown",
            "components#Button Unknown",
            "platform#fetch Covered",
            "platform#fetch Unknown",
        ]
    );
}

#[test]
fn parameter_decorator_factories_are_calls_in_the_defining_scope() {
    let calls = edges(
        r#"import { inject, validate, controller, route } from "decorators";
export function define() {
    @controller() class Router { @route() get() {} }
    class Service {
        constructor(@inject() client: unknown) {}
        run(@validate() ...args: string[]) {}
    }
}"#,
        &[],
    );
    assert_eq!(
        calls,
        [
            "decorators#controller Conservative Syntactic",
            "decorators#inject Conservative Syntactic",
            "decorators#route Conservative Syntactic",
            "decorators#validate Conservative Syntactic",
        ]
    );
}

#[test]
fn use_callback_forwards_an_import_without_another_hook_to_drive_propagation() {
    let report = check_report(
        r#"import { useCallback } from "react";
import { target } from "demo";
export function memo() {
    const local = useCallback(target, []);
    local();
}
"#,
        &[],
        EDGE_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    let at_line = |line: u64| {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        messages
    };
    assert_eq!(at_line(4), ["react#useCallback Conservative Syntactic"]);
    assert_eq!(at_line(5), ["demo#target Conservative Syntactic"]);
}

#[test]
fn open_targets_cannot_prove_guards_cleanup_or_sanitization() {
    let calls = check_rule(
        r#"import { authorize, release } from "pkg";
function write() {}
function begin() {}
function localGuard() {}
function clean(_: string) { return "masked"; }
export function guard(flag: boolean, other: () => void) {
    const check = flag ? authorize : other;
    check();
    write();
}
export function cleanup(flag: boolean, other: () => void) {
    begin();
    const close = flag ? release : other;
    close();
}
export function sanitize(flag: boolean, token: string, opaque: (value: string) => string) {
    const format = flag ? clean : opaque;
    const formatted = format(token);
    console.log(formatted);
}
export function and(flag: boolean) { flag && localGuard(); write(); }
export function or(flag: boolean) { flag || localGuard(); write(); }
export function fallback(value?: string) { value ?? localGuard(); write(); }
export function ternary(flag: boolean) { flag ? localGuard() : undefined; write(); }
export function test() { localGuard() && true; write(); }
export function andAssign(x: boolean) { x &&= localGuard(); write(); }
export function orAssign(x: boolean) { x ||= localGuard(); write(); }
export function coalesceAssign(x?: boolean) { x ??= localGuard(); write(); }
export function nullable(flag: boolean) {
    const maybeGuard = flag ? localGuard : null;
    try { maybeGuard(); } catch {}
    write();
}
function localBegin() {}
function localRelease() {}
export function nullableCleanup(flag: boolean) {
    const close = flag ? localRelease : null;
    localBegin();
    try { close(); } catch {}
}
"#,
        &[],
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check open sites", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>, data: DataFlow<'_>) -> RuleResult {
    let guards = GuardPattern::call_any(["pkg#authorize", "localGuard"]);
    for item in control.guard_outcomes(GuardQuery::new(EventPattern::call("write"), guards)) {
        ctx.report(Diagnostic::info(ctx.rule_id(), item.file(), item.range(), format!("guard {:?}", item.outcome())));
    }
    let mut lifecycle = LifecycleQuery::new(EventPattern::call("begin"), EventPattern::call("pkg#release"));
    lifecycle.report_unknown_coverage = true;
    for item in control.missing_cleanup(lifecycle) {
        ctx.report(item.diagnostic(ctx.rule_id(), format!("cleanup {:?}", item.status())));
    }
    let mut local = LifecycleQuery::new(EventPattern::call("localBegin"), EventPattern::call("localRelease"));
    local.report_unknown_coverage = true;
    for item in control.missing_cleanup(local) {
        ctx.report(item.diagnostic(ctx.rule_id(), format!("local cleanup {:?}", item.status())));
    }
    let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::logger());
    flow.minimum_precision = PolicyPrecision::Heuristic;
    flow.barriers = BarrierPattern::call_any(["clean"]);
    for item in data.forbidden(flow) {
        ctx.report(item.diagnostic(ctx.rule_id(), "unsanitized"));
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "cleanup Unknown",
            "guard Covered",
            "guard Unknown",
            "guard Unknown",
            "guard Violation",
            "guard Violation",
            "guard Violation",
            "guard Violation",
            "guard Violation",
            "guard Violation",
            "guard Violation",
            "local cleanup Unknown",
            "unsanitized",
        ]
    );
}

#[test]
fn parameter_decorators_use_the_receiver_and_bindings_of_the_enclosing_scope() {
    let calls = guard_results(
        r#"import { save } from "pkg";
function localGuard(x: unknown): any { return x; }
class Base {}
class Before extends Base { constructor() { try { class C { m(@localGuard(this) x: string) {} } } catch {} save(); super(); } }
class Ctor extends Base { constructor() { try { class C { constructor(@localGuard(this) x: string) {} } } catch {} save(); super(); } }
class After extends Base { constructor() { super(); try { class C { m(@localGuard(this) ...xs: string[]) {} } } catch {} save(); } }
export function missing() { try { class C { m(@localGuard(x) x: string) {} } } catch {} save(); }
export function late() { try { class C { m(@localGuard(x) x: string) {} } } catch {} save(); const x = "late"; }
export function ok(x) { try { class C { m(@localGuard(x) x: string) {} } } catch {} save(); }
"#,
    );
    assert_eq!(
        calls,
        [
            "04 Violation",
            "05 Violation",
            "06 Covered",
            "07 Violation",
            "08 Violation",
            "09 Covered"
        ]
    );

    let calls = edges(
        r#"function factory() { return () => {}; }
function other() {}
export function main() {
    class C { constructor(@factory() factory) {} }
    new C(other);
}"#,
        &[],
    );
    assert!(
        calls.iter().any(|c| c == "factory Exact PointsTo"),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|c| c.starts_with("other ")), "{calls:?}");
}

#[test]
fn erased_class_keys_and_throwing_jsx_factories_cannot_prove_guard_coverage() {
    let calls = guard_results(
        r#"import { save } from "pkg";
function localGuard(): "key" { return "key"; }
export function ambient() { class C { declare [localGuard()]: string } save(); }
export function method() { abstract class C { abstract [localGuard()](): string } save(); }
export function field() { abstract class C { abstract [localGuard()]: string } save(); }
export function overload() { class C { [localGuard()](): void; key() {} } save(); }
export function concrete() { class C { [localGuard()]() {} } save(); }
export function App(key) { return <button onClick={() => { try { const el = <div key={key} />; localGuard(); } catch {} save(); }} />; }
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Violation",
            "04 Violation",
            "05 Violation",
            "06 Violation",
            "07 Covered",
            "08 Violation"
        ]
    );
}

#[test]
fn hook_spreads_keep_possible_callbacks_at_registration_and_invocation() {
    let calls = edges(
        r#"import { useCallback, useEffect } from "react";
import { load, refresh } from "pkg";
function save() {}
function changed() {}
export function App(empty) {
    const args = [save, []] as const;
    const alias = args;
    alias[0] = changed;
    const cb = useCallback(...args);
    cb();
    const imp = [load, []] as const;
    const named = useCallback(...imp);
    named();
    useEffect(...empty, refresh, []);
    return <button onClick={cb}/>;
}"#,
        &[],
    );
    for name in ["save", "changed"] {
        assert_eq!(
            calls
                .iter()
                .filter(|c| **c == format!("{name} Conservative Model"))
                .count(),
            1,
            "{calls:?}"
        );
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
    }
    assert!(
        !calls.iter().any(|c| c == "pkg#load Conservative Model"),
        "{calls:?}"
    );
    for edge in [
        "pkg#load Conservative Syntactic",
        "pkg#refresh Conservative Model",
    ] {
        assert!(calls.iter().any(|c| c == edge), "{calls:?}");
    }
    assert!(!calls.iter().any(|c| c.contains(" Exact ")), "{calls:?}");
}

#[test]
fn array_mutations_in_jsx_handlers_open_indexed_and_iterated_targets() {
    let calls = edges(
        r#"function old() {}
function inserted() {}
function moved() {}
function custom() {}
function stable() {}
export function App() {
    return <button onClick={() => {
        const a = [old]; const alias = a; alias.splice(0, 1, inserted);
        for (const f of a) f();
        const b = [old]; b.fill(inserted);
        for (const f of b) f();
        const c = [old, moved]; c.reverse(); c[0]();
        const d = [old, moved]; d.shift(); const [first] = d; first();
        const e = [old]; e.unshift(inserted); e[0]();
        const g = [old]; g[Symbol.iterator] = function*() { yield custom; };
        for (const f of g) f();
        const unchanged = [stable]; unchanged[0]();
    }} />;
}"#,
        &[],
    );
    for (name, count) in [("old", 6), ("inserted", 3), ("moved", 2)] {
        assert_eq!(
            calls
                .iter()
                .filter(|c| **c == format!("{name} Conservative PointsTo"))
                .count(),
            count,
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.iter().any(|c| c == "stable Exact PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn shrinking_an_array_lets_push_replace_a_known_callback() {
    let calls = edges(
        r#"function old() {}
function fresh() {}
function stable() {}
export function App() {
    return <button onClick={() => {
        const a = [old]; const alias = a;
        alias.length = 0; a.push(fresh); a[0]();
        const b = [old]; Object.assign(b, {length: 0}); b.push(fresh); b[0]();
        const c = [old]; Object.defineProperty(c, "length", {value: 0});
        c.push(fresh); c[0]();
        const d = [stable]; d.push(fresh); d[0]();
    }} />;
}"#,
        &[],
    );
    for name in ["old", "fresh"] {
        let expected = format!("{name} Conservative PointsTo");
        assert_eq!(
            calls.iter().filter(|c| **c == expected).count(),
            3,
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.iter().any(|c| c == "stable Exact PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn class_keys_use_the_enclosing_super_and_bodies_use_the_new_class() {
    let calls = edges(
        r#"class A { static key() { return "outer"; } }
class B { static key() { return "inner"; } }
class X extends A {
    static run() {
        class C extends B {
            static [super.key()];
            [super.key()]() {}
            static own() { super.key(); }
        }
        C.own();
    }
}
X.run();"#,
        &[],
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| *c == "A.key Exact PointsTo")
            .count(),
        2,
        "{calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| *c == "B.key Exact PointsTo")
            .count(),
        1,
        "{calls:?}"
    );
}

#[test]
fn guard_proofs_respect_var_initialization_and_switch_dispatch_order() {
    let calls = guard_results(
        r#"import { save } from "pkg";
export function early() { try { class C extends localGuard() {} } catch {} save(); }
early();
var localGuard = () => Object;
try { localGuard(); } catch {} save();
export function skipped(x) { if (x) var localGuard = () => Object; try { localGuard(); } catch {} save(); }
export function argument() { function localGuard() {} try { absent(localGuard()); } catch {} save(); var absent = () => {}; }
export function dispatch(x) { switch (x) { default: save(); break; case localGuard(): break; } }
export function ordinary() { save(); localGuard(); }
export function bypass(x) { switch (x) { case 1: default: save(); break; case localGuard(): break; } }
"#,
    );
    assert_eq!(
        calls,
        [
            "02 Violation",
            "05 Covered",
            "06 Violation",
            "07 Covered",
            "08 Covered",
            "09 Violation",
            "10 Violation"
        ]
    );
}

#[test]
fn bound_guards_check_writes_in_switch_and_deferred_jsx_order() {
    let calls = check_rule(
        r#"function op(x) {}
function guard(x) {}
export function changed(c,x,y) { switch (c) { default: x=y; op(x); break; case guard(x): break; } }
export function unchanged(c,x) { switch (c) { default: op(x); break; case guard(x): break; } }
export function key(x,y) { guard(x); return <div key={op(x)} p={x=y}/>; }
export function stable(x,y) { guard(x); return <div key={op(x)} p={y=x}/>; }
export function plain(x,y) { guard(x); x=y; op(x); }
export function pattern(c,x,y) { switch(c){default:[x]=[y];op(x);break; case guard(x):break;} }
export function caught(x,y) { guard(x); try {throw {x:y}} catch({x}){op(x)} }
export function deferred(x,y) { guard(x); return <div key={op(x)} p={([x]=[y])}/>; }
export function conditional(flag,x,y) { switch(7){default:op(x);break; case guard(flag ? y : x):break;} }
export function logical(x,y) { switch(7){default:op(x);break; case guard(y || x):break;} }
export function nullish(x,y) { guard(x); op(y ?? x); }
export function short(x,y) { guard(x); op(y && x); }
export function assign(x,y) { switch(0){default:op(x=y);break; case guard(x):break;} }
export function update(x) { switch(0){default:op(++x);break; case guard(x):break;} }
export function direct(x,y) { guard(x); op(x=y); }
export function after(x,y) { guard(x); op(x); x=y; }
export function captured(x,y) { switch(0){default:op(x);break; case guard(x):case (()=>{x=y})():break;} }
export function declared(x,y) { function rebind(){x=y} guard(x); rebind(); op(x); }
export function method(x,y) { const o={m(){x=y}}; guard(x); o.m(); op(x); }
export function instance(x,y) { class K {m(){x=y}} guard(x); new K().m(); op(x); }
export function argument(x,y) { function rebind(){x=y} guard(x); op(x,rebind()); }
export function shadow(x,y) { function rebind(x){x=y} guard(x); rebind(y); op(x); }
export function getter(x,y) { const o={get z(){x=y;return 1}}; guard(x); o.z; op(x); }
export function implicit(x,y) { guard(x); `${{toString(){x=y;return ""}}}`; op(x); }
let shared=1; function change(){shared=2}
export function outer() { guard(shared); change(); op(shared); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check identity", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut query = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
    query.max_paths = 32;
    query.argument_binding = Some(ArgumentBinding::new(0,0));
    for hit in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
            format!("{:02} {:?}", hit.range().start_line, hit.outcome())));
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Unknown",
            "04 Covered",
            "05 Unknown",
            "06 Covered",
            "07 Unknown",
            "08 Unknown",
            "09 Unknown",
            "10 Unknown",
            "11 Unknown",
            "12 Unknown",
            "13 Unknown",
            "14 Unknown",
            "15 Unknown",
            "16 Unknown",
            "17 Unknown",
            "18 Covered",
            "19 Unknown",
            "20 Unknown",
            "21 Unknown",
            "22 Unknown",
            "23 Unknown",
            "24 Covered",
            "25 Unknown",
            "26 Unknown",
            "28 Unknown"
        ]
    );
}

#[test]
fn a_custom_iterator_cannot_establish_a_destructured_guard() {
    let outcomes = guard_results(
        r#"import { save } from "pkg";
function localGuard() {} function noop() {}
export function App() {
    const a = [localGuard]; const alias = a; alias[Symbol.iterator] = function*() { yield noop; };
    const [f] = a; f(); save(); return <div/>;
}
export function Stable() { const b = [localGuard]; const [f] = b; f(); save(); return <div/>; }
export function Later() { return <button onClick={() => {
    const a = [localGuard]; const invoke = () => { const [f] = a; f(); save(); };
    a[Symbol.iterator] = function* () { yield noop }; invoke();
}}/>; }
function replace(a) { a[Symbol.iterator] = function* () { yield noop }; }
export function Helper() { return <button onClick={() => {
    const a = [localGuard]; replace(a); const [f] = a; f(); save();
}}/>; }
"#,
    );
    assert_eq!(
        outcomes,
        ["05 Unknown", "07 Covered", "09 Unknown", "14 Unknown"]
    );
}

#[test]
fn custom_iterators_and_indirect_mutations_cannot_fix_the_original_target() {
    let calls = edges(
        r#"function first() {}
function second() {}
export function App() {
    return <button onClick={() => {
        const a = [first]; const alias = a;
        alias[Symbol.iterator] = function* () { yield second; };
        const [f] = a; f();
        const b = [first]; b.fill.call(b, second); b[0]();
        const c = [first]; const fill = c.fill.bind(c); fill(second); c[0]();
        const d = [first]; d.fill.apply(d, [second]); d[0]();
        const o = {f:first}; Reflect.set(o, "f", second); o.f();
    }}/>;
}"#,
        &[],
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("first Exact")),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "second Conservative PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn spread_models_keep_fields_written_through_binding_aliases() {
    let calls = edges(
        r#"import {useQuery} from "@tanstack/react-query";
import {createBrowserRouter} from "react-router-dom";
function initial() {}
function click() {}
function query() {}
function route() {}
export function App() {
    const props = {onClick: initial}; const alias = props; alias.onClick = click;
    const options = {}; const q = options; q.queryFn = query;
    const paths = {}; const p = paths; p.loader = route;
    useQuery({...options}); createBrowserRouter([{...paths}]);
    return <button {...props}/>;
}"#,
        &[],
    );
    for name in ["initial", "click", "query", "route"] {
        assert!(
            calls.contains(&format!("{name} Conservative Model")),
            "{calls:?}"
        );
    }
}

#[test]
fn member_arguments_are_scheduled_only_when_passed_to_a_hook() {
    let source = r#"import {useEffect} from "react";
function op() {}
export function App() {
    const obj = {f:op};
    useEffect(obj.f, []);
    useEffect(obj["f"], []);
    obj.f();
}"#;
    let calls = edges(source, &[]);
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("op ")).count(),
        3,
        "{calls:?}"
    );
    let outcomes = check_rule(
        source,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check member calls", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let query = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
    for hit in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
            format!("{:02} {:?}", hit.range().start_line, hit.outcome())));
    }
    Ok(())
}
"#,
    );
    assert_eq!(outcomes, ["05 Unknown", "06 Unknown", "07 Violation"]);
}

#[test]
fn explicit_receivers_and_destructured_mutators_open_jsx_callback_targets() {
    let calls = edges(
        r#"function old() {}
function fresh() {}
function stable() {}
export function App() {
    return <button onClick={() => {
        const a = [old]; Reflect.apply(a.unshift, a, [fresh]); a[0]();
        const b = [old]; Reflect.apply(Array.prototype.fill, b, [fresh]); b[0]();
        const c = [old]; const {fill} = c; fill.call(c, fresh); c[0]();
        const d = [old]; Function.prototype.call.call(d.fill, d, fresh); d[0]();
        const e = {f:old}; const R = Reflect; R.set(e, "f", fresh); e.f();
        const f = {f:old}; const {set} = Reflect; set(f, "f", fresh); f.f();
        const g = {f:old}; Reflect.set.call(null, g, "f", fresh); g.f();
        const h = {f:old}; globalThis.Reflect.set(h, "f", fresh); h.f();
        const i = [old]; i.fill.bind(i).call(null, fresh); i[0]();
        const j = [old]; Reflect.apply(j.fill.bind(j), null, [fresh]); j[0]();
        const k = [old]; Reflect.set(k, 0, fresh); k[0]();
        const keep = [stable]; const {reverse} = keep; keep[0]();
    }}/>;
}"#,
        &[],
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("old Exact")),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "fresh Conservative PointsTo"),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "stable Exact PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn replacing_an_array_prototype_can_change_iteration_without_changing_slots() {
    let calls = edges(
        r#"function old() {}
function fresh() {}
function stable() {}
function invoke(f) { f(); }
export function App() {
    return <button onClick={() => {
        const a = [old];
        Object.setPrototypeOf(a, { [Symbol.iterator]: function*() { yield fresh } });
        invoke(...a);
        const b = [old];
        Reflect.setPrototypeOf(b, { *[Symbol.iterator]() { yield fresh } });
        const [f] = b; f();
        const c = [stable]; const [keep] = c; keep();
    }}/>;
}"#,
        &[],
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("old Exact")),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "stable Exact PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn guard_budgets_count_one_direct_and_scheduled_operation_per_site() {
    let calls = check_rule(
        r#"import { useEffect } from "react";
export function first() { useEffect(useEffect, []); }
export function second() { useEffect(useEffect, []); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Compare guard budgets", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for limit in [1, 2, 20] {
        let mut query = GuardQuery::new(EventPattern::call("react#useEffect"), GuardPattern::call_any(["guard"]));
        query.report_unknown_coverage = true;
        query.max_paths = limit;
        for result in control.guard_outcomes(query.clone()) {
            ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(),
                format!("out {limit} {:?}", result.outcome())));
        }
        for hit in control.missing_guard(query) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("missing {limit} {:?}", hit.status())));
        }
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "missing 1 BudgetExceeded",
            "missing 2 Heuristic",
            "missing 2 Heuristic",
            "missing 20 Heuristic",
            "missing 20 Heuristic",
            "out 1 Violation",
            "out 2 Violation",
            "out 2 Violation",
            "out 20 Violation",
            "out 20 Violation",
        ]
    );
}

#[test]
fn timer_registration_is_not_a_direct_callback_or_a_flow_into_its_arguments() {
    let calls = check_rule(
        r#"function save(...args) {}
function guard() {}
export function App() { return <button onClick={() => {
    const token = 5;
    setTimeout(save, token);
    guard();
    setInterval(save, token);
    queueMicrotask(save);
    Promise.resolve().then(save);
    save(token);
}}/>; }
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check callback roles", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, data: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let query = GuardQuery::new(EventPattern::call("save"), GuardPattern::call_any(["guard"]));
    for hit in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
            format!("guard {:02} {:?}", hit.range().start_line, hit.outcome())));
    }
    for i in [None, Some(0), Some(1)] {
        let sink = i.map_or_else(|| SinkPattern::call("save"), |p| SinkPattern::call_argument("save",p));
        let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), sink);
        flow.minimum_precision = PolicyPrecision::Heuristic;
        for hit in data.forbidden(flow) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("flow {i:?}")));
        }
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "flow None",
            "flow Some(0)",
            "guard 05 Unknown",
            "guard 07 Unknown",
            "guard 08 Unknown",
            "guard 09 Unknown",
            "guard 10 Covered"
        ]
    );
}

#[test]
fn conditional_mutators_and_aliased_property_writers_do_not_fix_array_slots() {
    let calls = edges(
        r#"function old() {}
function fresh() {}
function override() {return []}
function stable() {}
export function App(flag) {
    return <button onClick={() => {
        const a = [old, fresh]; if (flag) a.reverse = override;
        a.reverse(); a[0]();
        const b = [old, fresh]; b.reverse = Array.prototype.reverse;
        b.reverse(); b[0]();
        const c = [old]; const assign = Object.assign;
        assign(c, {0:fresh}); c[0]();
        const d = [old]; const {defineProperty} = Object;
        defineProperty(d, "0", {value:fresh}); d[0]();
        const e = [old]; const O = Object;
        O.defineProperties(e, {0:{value:fresh}}); e[0]();
        const j = [old]; const setProto = Object.setPrototypeOf;
        setProto(j, { *[Symbol.iterator]() { yield fresh } }); const [g] = j; g();
        const keep = [stable]; keep[0]();
    }}/>;
}"#,
        &[],
    );
    for name in ["old", "override"] {
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.iter().any(|c| c == "stable Exact PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn spreads_read_module_constants_declared_after_their_consumer() {
    let calls = edges(
        r#"import { save, fetchItems, load } from "pkg";
import {useQuery} from "@tanstack/react-query";
import {createBrowserRouter} from "react-router-dom";
export function App() {
    useQuery({...options});
    createBrowserRouter([{...route}]);
    return <button {...props}/>;
}
export function Aliases() {
    const o = options, r = route, p = props;
    useQuery({...o});
    createBrowserRouter([{...r}]);
    return <button {...p}/>;
}
const props = {onClick: save};
const options = {queryFn: fetchItems};
const route = {loader: load};
"#,
        &[],
    );
    for name in ["save", "fetchItems", "load"] {
        assert!(
            calls
                .iter()
                .filter(|c| **c == format!("pkg#{name} Conservative Model"))
                .count()
                == 2,
            "{calls:?}"
        );
    }
}

#[test]
fn timer_spreads_can_supply_the_callback_or_its_arguments() {
    let report = check_report(
        r#"function run(x) { x() }
function first() {}
function other() {}
function delayed(x,y) { y() }
function last() {}
const args = [0, first];
run(other);
setTimeout(run, ...args);
const empty = [];
const values = [other, last];
setTimeout(...empty, delayed, 0, ...values);
function timer(arg) { arg() }
function delay() {}
function actual() {}
setTimeout(timer, delay, actual);
"#,
        &[],
        EDGE_RULE,
    );
    let hits = diagnostics_for_rule(&report, "local/boundary");
    let at = |line: u32| {
        hits.iter()
            .filter(|hit| hit["range"]["start_line"] == line)
            .map(|hit| hit["message"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    // The spread weakens only the values it brings. `other` is also passed
    // to `run` by a call without one.
    for (line, target, precision) in [
        (1, "first", "Heuristic"),
        (1, "other", "Conservative"),
        (4, "last", "Heuristic"),
    ] {
        assert!(
            at(line).contains(&format!("{target} {precision} PointsTo").as_str()),
            "{hits:?}"
        );
        assert!(
            !at(line).contains(&format!("{target} Exact PointsTo").as_str()),
            "{hits:?}"
        );
    }
    assert!(at(11).contains(&"delayed Conservative Model"), "{hits:?}");
    assert!(at(12).iter().any(|m| m.starts_with("actual ")), "{hits:?}");
    assert!(!at(12).iter().any(|m| m.starts_with("delay ")), "{hits:?}");
}

#[test]
fn array_methods_and_property_writers_can_mutate_indirect_receivers() {
    let calls = edges(
        r#"function old() {}
function fresh() {}
function override() {}
function flip(a, flag) { if (flag) a.reverse = override; a.reverse(); }
export function App() {
    return <button onClick={() => {
        const a = [old, fresh]; flip(a, false); a[0]();
        const b = [old]; Object.assign.bind(null, b).call(null, {0:fresh}); b[0]();
        const c = [old]; Object.assign.bind(null, c).apply(null, [{0:fresh}]); c[0]();
        const d = [old]; const write = Object.assign.bind(null, d);
        Reflect.apply(write, null, [{0:fresh}]); d[0]();
        const e = [old]; const obj = {write: Object.assign}; obj.write(e, {0:fresh}); e[0]();
        const f = [old]; f.push = Array.prototype.unshift; f.push(fresh); f[0]();
    }}/>;
}"#,
        &[],
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("old Exact") || c.starts_with("override Exact")),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"flip Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn reflect_set_can_install_an_iterator_through_the_prototype_setter() {
    let calls = edges(
        r#"function old() {}
function fresh() {}
export function App() { return <button onClick={() => {
    const a = [old];
    Reflect.set(a, "__proto__", { *[Symbol.iterator]() { yield fresh } });
    const [f] = a; f();
}}/>; }"#,
        &[],
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("old Exact")),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c.ends_with("Conservative Model")),
        "{calls:?}"
    );
}

#[test]
fn shared_finally_continuations_cannot_refute_guard_coverage() {
    let outcomes = guard_results(
        r#"import { save } from "pkg";
function localGuard() {} function cleanup() {}
export function early(flag) { try { if (flag) return; localGuard() } finally { cleanup() } save(); }
export function abrupt(flag) { try { if (flag) throw 1; localGuard() } finally { cleanup() } save(); }
export function outside(flag) { if (flag) { try { localGuard() } finally { cleanup() } } save(); }
export function covered() { localGuard(); try {} finally {cleanup()} save(); }
"#,
    );
    assert_eq!(
        outcomes,
        ["03 Unknown", "04 Unknown", "05 Violation", "06 Covered"]
    );
}

#[test]
fn stored_property_writers_follow_heap_slots_and_function_arguments() {
    let calls = edges(
        r#"function spread() {}
function collection() {}
function parameter() {}
function returned() {}
function receiver() {}
function bound() {}
function reflect() {}
function array() {}
function stable() {}
function fresh() {}
function identity(x) { return x; }
export function App() {
    return <button onClick={() => {
        const a = [spread]; const o = {w: Reflect.set}; const p = {...o};
        p.w(a, 0, fresh); a[0]();
        const b = [collection]; const m = new Map([["w", Reflect.set]]);
        m.get("w")(b, 0, fresh); b[0]();
        const c = [parameter]; function invoke(x) { x.w(c, 0, fresh); }
        invoke(o); c[0]();
        const d = [returned]; identity(Object.assign)(d, {0: fresh}); d[0]();
        const e = [receiver]; identity(Reflect.set)({}, 0, fresh, e); e[0]();
        const h = [bound]; const z = {w: Reflect.set.bind(null, h)};
        const copy = {...z}; copy.w(0, fresh); h[0]();
        const i = [reflect]; function assign(x) { x.set(i, 0, fresh); }
        assign(Reflect); i[0]();
        const j = [array]; function fill(x) { x.w.call(j, fresh); }
        fill({w:j.fill}); j[0]();
        const keep = [stable]; identity(keep); keep[0]();
    }}/>;
}"#,
        &[],
    );
    for name in [
        "spread",
        "collection",
        "parameter",
        "returned",
        "receiver",
        "bound",
        "reflect",
        "array",
    ] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.contains(&"stable Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn indexed_reads_follow_writers_inserted_without_a_known_position() {
    let calls = edges(
        r#"function pushed() {}
function prepended() {}
function spliced() {}
function joined() {}
function method() {}
function dynamic() {}
function later() {}
function conditional() {}
function other() {}
function stable() {}
function fresh() {}
function noop() {}
export function App(index) {
    return <button onClick={() => {
        const a = [pushed]; const h = []; const alias = h;
        alias.push(Reflect.set); h[0](a, 0, fresh); a[0]();
        const b = [prepended]; const u = [];
        u.unshift(Object.assign); u[0](b, {0: fresh}); b[0]();
        const c = [spliced]; const s = [];
        s.splice(0, 0, Reflect.set); s[0](c, 0, fresh); c[0]();
        const d = [joined]; const j = [].concat([Reflect.set]);
        j[0](d, 0, fresh); d[0]();
        const e = [method]; const m = [];
        m.push(e.fill); m[0].call(e, fresh); e[0]();
        const f = [dynamic]; const v = [Reflect.set];
        v[index](f, 0, fresh); f[0]();
        const g = [later]; const l = []; l.push(Reflect.set);
        l[0](g, 0, fresh); g[0](); l[0] = other;
        const k = [conditional]; const cbs = [];
        if (index) cbs[0] = other;
        cbs.push(Reflect.set); cbs[0](k, 0, fresh); k[0]();
        const keep = [stable]; const known = [noop, Reflect.set];
        known.push(Reflect.set);
        known[0](keep, 0, fresh); keep[0]();
    }}/>;
}"#,
        &[],
    );
    for name in [
        "pushed",
        "prepended",
        "spliced",
        "joined",
        "method",
        "dynamic",
        "later",
        "conditional",
    ] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        !calls.iter().any(|c| c.starts_with("other Exact")),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"stable Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn guard_identity_accounts_for_writes_during_both_argument_lists() {
    let calls = check_rule(
        r#"function op(a, b) {}
function guard(a, b) {}
export function later(x,y) { guard(x); op(x, x=y); }
export function conditional(x,y,c) { guard(x); op(x, c ? x=y : 0); }
export function guardWrite(x,y) { guard(x, x=y); op(x); }
export function guardConditional(x,y,c) { guard(x, c ? x=y : 0); op(x); }
export function branch(x,y,c) { guard(x); if (c) x=y; op(x); }
export function last(x,y) { guard(0, x); op(x=y, x); }
export function lastGuard(x,y) { guard(x=y, x); op(0, x); }
export function unchanged(x,y) { guard(x); op(x, y=x); }
export function before(x,y) { guard(x); x=y; op(x, 0); }
export function post(x) { guard(x++); op(x); }
export function lastPost(x) { guard(0, x--); op(0, x); }
export function prefix(x) { guard(++x); op(x); }
export function alias(x) { const y=x; guard(0,x); op(x=y,x); }
export function field(x,y) { guard(0,x); op(x.p=y,x); }
export function sibling(x,y) { guard(0,x.p); op(x.q=y,x.p); }
export function iter(x) { guard(x); for (x of [x]) { op(x); } }
export function back(x,y,c) { guard(x); while (c()) { op(x); x=y; } }
export function nested(x,y) { function change(){ [x]=[y] } switch(1){default:change();op(x);break; case guard(x):break;} }
export function getter(x,y) { const o={get m(){ ({x}={x:y}); return 1 }}; guard(x); o.m; op(x); }
export function pattern(x,y) { function change(){ ({a:[x=0]}={a:[y]}) } guard(x); change(); op(x); }
export function rest(x,y) { function change(){ [...x]=y } guard(x); change(); op(x); }
export function other(x,y) { function change(){ [y]=[x] } guard(x); change(); op(x); }
export function member() { const x={p:1}; function change(){ x.p++ } guard(x.p); change(); op(x.p); }
export function fallback() { let x=1,y=0; function change(){ [y=(x=2)]=[] } guard(x); change(); op(x); }
export function key() { let x=1,y=0; function change(){ ({[x=2]:y}={2:3}) } guard(x); change(); op(x); }
export function sameObject() { const x={p:1}, b=x; guard(x.p); b.p=2; op(x.p); }
export function capturedAlias() { const x={p:1}, b=x; function change(){ b.p=2 } guard(x.p); change(); op(x.p); }
export function readOnly() { const x={p:1}; guard(x.p); op(x.p); }
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check argument evaluation", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for position in 0..=1 {
        let mut query = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
        query.max_paths = 32;
        query.argument_binding = Some(ArgumentBinding::new(position, position));
        for hit in control.guard_outcomes(query.clone()) {
            let line = hit.range().start_line;
            if matches!(line, 8 | 9 | 13 | 15..=17) == (position == 1) {
                ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
                    format!("{line:02} {:?}", hit.outcome())));
            }
        }
        // The ordering-only query does not request an identity proof.
        for hit in control.missing_guard(query) {
            ctx.report(hit.diagnostic(ctx.rule_id(), "missing"));
        }
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Unknown",
            "04 Unknown",
            "05 Unknown",
            "06 Unknown",
            "07 Unknown",
            "08 Unknown",
            "09 Covered",
            "10 Covered",
            "11 Unknown",
            "12 Unknown",
            "13 Unknown",
            "14 Covered",
            "15 Unknown",
            "16 Unknown",
            "17 Unknown",
            "18 Unknown",
            "19 Unknown",
            "20 Unknown",
            "21 Unknown",
            "22 Unknown",
            "23 Unknown",
            "24 Covered",
            "25 Unknown",
            "26 Unknown",
            "27 Unknown",
            "28 Unknown",
            "29 Unknown",
            "30 Covered",
        ]
    );
}

#[test]
fn stored_spreads_can_be_empty_before_a_property_writer_destination() {
    let calls = edges(
        r#"function one() {}
function many() {}
function reflect() {}
function set() {}
function fresh() {}
function keep() {}
export function single() {
    const a=[one], e=[]; Object.defineProperty(...e,a,0,{value:fresh}); a[0]();
}
export function multiple() {
    const b=[many], e=[]; Object.defineProperties(...e,b,{0:{value:fresh}}); b[0]();
}
export function reflected() {
    const d=[reflect], e=[]; Reflect.defineProperty(...e,d,0,{value:fresh}); d[0]();
}
export function written() {
    const f=[set], e=[]; Reflect.set(...e,f,0,fresh); f[0]();
}
export function stable() { const a=[keep]; a[0](); }"#,
        &[],
    );
    for name in ["one", "many", "reflect", "set"] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.contains(&"keep Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn indexed_reads_preserve_inserted_objects_and_callback_labels() {
    let calls = edges(
        r#"import {save, fetchItems} from "pkg";
import {useQuery} from "@tanstack/react-query";
function nested() {}
function applied() {}
function copied() {}
function receiver() {}
function fresh() {}
export function App() {
    const handlers=[]; handlers.push(save);
    const opts=[]; opts.push({queryFn:fetchItems}); useQuery(opts[0]);
    return <><button onClick={handlers[0]}/><button onClick={()=>{
        const a=[nested], h=[]; h.push({write:Reflect.set}); h[0].write(a,0,fresh); a[0]();
        const b=[applied], j=[]; j.push(Reflect.set); Reflect.apply(j[0],null,[b,0,fresh]); b[0]();
        const c=[copied], k=[]; k.push(Reflect.set); const copy={...k}; copy[0](c,0,fresh); c[0]();
        const d=[receiver], l=[]; l.push(d); l[0].fill(fresh); d[0]();
    }}/></>;
}"#,
        &[],
    );
    for name in ["nested", "applied", "copied", "receiver"] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    for name in ["save", "fetchItems"] {
        assert!(
            calls.contains(&format!("pkg#{name} Conservative Model")),
            "{calls:?}"
        );
    }
}

#[test]
fn forwarded_calls_preserve_spreads_and_inserted_property_writers() {
    let calls = edges(
        r#"function called() {}
function stored() {}
function pushed() {}
function aliased() {}
function bound() {}
function leading() {}
function shifted() {}
function filled() {}
function stable() {}
function fresh() {}
function noop() {}
export function App() {
    return <button onClick={()=>{
        const a=[called], e=[];
        Reflect.set.call(null,...e,a,0,fresh); a[0]();
        const b=[stored], h=[];
        h.push(Reflect.apply); h[0](Reflect.set,null,[b,0,fresh]); b[0]();
        const c=[pushed], j=[];
        Reflect.apply(j.push,j,[Reflect.set]); j[0](c,0,fresh); c[0]();
        const d=[aliased], k=[], apply=Reflect.apply;
        apply(k.push,k,[Reflect.set]); k[0](d,0,fresh); d[0]();
        const f=[bound]; Reflect.set.bind(null,...e,f)(0,fresh); f[0]();
        const g=[leading]; Reflect.set.call(...e,null,g,0,fresh); g[0]();
        const l=[shifted], m=[];
        m.unshift.call(m,Reflect.set); m[0](l,0,fresh); l[0]();
        const n=[filled], p=[noop];
        Reflect.apply(p.fill,p,[Reflect.set]); p[0](n,0,fresh); n[0]();
        const keep=[stable], known=[noop];
        Reflect.apply(known.push,known,[Reflect.set]); known[0](keep,0,fresh); keep[0]();
    }}/>;
}"#,
        &[],
    );
    for name in [
        "called", "stored", "pushed", "aliased", "bound", "leading", "shifted", "filled",
    ] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.contains(&"stable Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn inherited_descriptor_values_can_replace_an_indexed_function() {
    let calls = edges(
        r#"function one() {}
function many() {}
function reflected() {}
function fresh() {}
export function App() { return <button onClick={()=>{
    const a=[one]; Object.defineProperty(a,0,{__proto__:{value:fresh},enumerable:true}); a[0]();
    const b=[many]; Object.defineProperties(b,{0:{__proto__:{get(){return fresh}},configurable:true}}); b[0]();
    const c=[reflected]; Reflect.defineProperty(c,0,{"__proto__":{value:fresh},configurable:true}); c[0]();
}}/>; }"#,
        &[],
    );
    for name in ["one", "many", "reflected"] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
}

#[test]
fn indirect_array_updates_in_separate_handlers_keep_reads_open() {
    let calls = edges(
        r#"function fresh() {}
function explicit() {}
function applied() {}
function bound() {}
function filled() {}
function callback() {}
function spread() {}
function rest() {}
function assigned() {}
function partial() {}
function heap() {}
function leading() {}
function middle() {}
function trailing() {}
function nested() {}
function stable() {}
export function App() { return <>
    <button onClick={()=>{const a=[explicit],e=[]; a.fill.call(...e,a,fresh); a[0]();}}/>
    <button onClick={()=>{const a=[applied],e=[]; Reflect.apply(...e,a.fill,a,[fresh]); a[0]();}}/>
    <button onClick={()=>{const a=[bound],e=[]; a.fill.bind(...e,a)(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[filled],e=[],w=[null]; w.fill(...e,a); w[0].fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[callback],e=[]; [1].forEach(function(){this.fill(fresh)},...e,a); a[0]();}}/>
    <button onClick={()=>{const a=[spread],b=[]; b.push({items:a}); const c={...b[0]}; c.items.fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[rest]; const {...c}={items:a}; c.items.fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[assigned]; let c; ({...c}={items:a}); c.items.fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[partial],w=[]; w.push(Reflect.set); const o={f:w[0].bind(null,a)}; o.f(0,fresh); a[0]();}}/>
    <button onClick={()=>{const a=[heap],w=[]; w.push(a.fill); const o={f:w[0].bind(a)}; o.f(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[leading],e=[]; Reflect.apply(...e,Reflect.set,null,[a,0,fresh]); a[0]();}}/>
    <button onClick={()=>{const a=[middle],e=[]; Reflect.apply(Reflect.set,...e,null,[a,0,fresh]); a[0]();}}/>
    <button onClick={()=>{const a=[trailing],e=[]; Reflect.apply(Reflect.set,null,...e,[a,0,fresh]); a[0]();}}/>
    <button onClick={()=>{const a=[nested],e=[],h=[]; h.push(Reflect.apply); h[0](...e,Reflect.set,null,[a,0,fresh]); a[0]();}}/>
    <button onClick={()=>{const a=[stable]; a[0]();}}/>
</>; }"#,
        &[],
    );
    for name in [
        "explicit", "applied", "bound", "filled", "callback", "spread", "rest", "assigned",
        "partial", "heap", "leading", "middle", "trailing", "nested",
    ] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.contains(&"stable Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn shallow_copies_keep_nested_own_values_without_inheriting_the_prototype() {
    let calls = edges(
        r#"function inherited() {}
function inheritedRest() {}
function own() {}
function ownRest() {}
function nested() {}
function stored() {}
function shared() {}
function other() {}
function untouched() {}
function fresh() {}
function spread(o) { const c={...o}; c.items?.fill(fresh); }
function rest(o) { const {...c}=o; c.items?.fill(fresh); }
export function App(flag) { return <button onClick={()=>{
    const a=[inherited]; spread(Object.create({items:a})); a[0]();
    const b=[inheritedRest]; rest(Object.create({items:b})); b[0]();
    const d=[own]; spread({items:d}); d[0]();
    const e=[ownRest]; rest({items:e}); e[0]();
    const f=[nested], boxes=[]; boxes.push({items:f});
    const first={...boxes[0]}; const next={...first}; next.items.fill(fresh); f[0]();
    const g=[stored], methods=[]; methods.push({deep:{write:Reflect.set}});
    const copy={...methods[0]}; copy.deep.write(g,0,fresh); g[0]();
    const h=[shared], i=[other], j=[untouched], sources=[];
    sources.push({items:h, extra:j}, {items:i, extra:j});
    const left={...sources[0]}, right={...sources[1]};
    const selected=flag ? left : right;
    selected.items.fill(fresh); h[0](); i[0](); j[0]();
}}/>; }"#,
        &[],
    );
    for name in ["inherited", "inheritedRest", "untouched"] {
        assert!(
            calls.contains(&format!("{name} Exact PointsTo")),
            "{calls:?}"
        );
    }
    for name in ["own", "ownRest", "nested", "stored", "shared", "other"] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
}

#[test]
fn indirect_writes_reach_arrays_through_property_and_iterator_reads() {
    let calls = edges(
        r#"function tagged() {}
function bound() {}
function iterated() {}
function accessor() {}
function inherited() {}
function dynamic() {}
function stable() {}
function fresh() {}
export function App() { return <>
    <button onClick={()=>{const a=[tagged], boxes=[]; boxes.push({items:a}); const b=boxes[0]; b.tag=1; const c={...b}; c.items.fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[bound], w=[]; w.push(Reflect.set.bind(null,{},0)); w[0](fresh,a); a[0]();}}/>
    <button onClick={()=>{const a=[iterated], rows=[a]; for (const [,row] of rows.entries()) row.fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[accessor], box={get items(){return a}}; box.items.fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[inherited], box={__proto__:{items:a}}; box.items.fill(fresh); a[0]();}}/>
    <button onClick={()=>{const a=[dynamic], w={write:Reflect.set}; const k=Object.keys(w)[0]; w[k](a,0,fresh); a[0]();}}/>
    <button onClick={()=>{const a=[stable], box={__proto__:{items:a}}; const copy={...box}; copy.items?.fill(fresh); a[0]();}}/>
</>; }"#,
        &[],
    );
    for name in [
        "tagged",
        "bound",
        "iterated",
        "accessor",
        "inherited",
        "dynamic",
        // An unknown implementation of entries may return an escaped
        // array from another handler. Check the spread alone below.
        "stable",
    ] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    let calls = edges(
        r#"function stable() {} function fresh() {}
export function App() { return <button onClick={()=>{
    const a=[stable], box={__proto__:{items:a}};
    const copy={...box}; copy.items?.fill(fresh); a[0]();
}}/>; }"#,
        &[],
    );
    assert!(
        calls.contains(&"stable Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn projected_guards_require_a_stable_key_and_no_intervening_mutation() {
    let calls = check_rule(
        r#"function guard(x) {}
function op(x) {}
export function App() { return <>
    <button onClick={()=>{const a=[1,2]; let i=0; guard(a[i++]); op(a[i++]);}}/>
    <button onClick={()=>{const a=[1,2]; let i=0; guard(a[i]); i++; op(a[i]);}}/>
    <button onClick={()=>{const a={x:1,y:2}, keys={left:'x',right:'y'}; guard(a[keys.left]); op(a[keys.right]);}}/>
    <button onClick={()=>{const a=[1,2]; guard(a[0]); a.reverse(); op(a[0]);}}/>
    <button onClick={()=>{const x={p:1}, b=x; guard(x.p); Object.assign(b,{p:2}); op(x.p);}}/>
    <button onClick={()=>{const x={p:1}, b=x; guard(x.p); delete b.p; op(x.p);}}/>
    <button onClick={()=>{const x={p:1}, b=x; guard(x.p); Reflect.set(b,"p",2); op(x.p);}}/>
    <button onClick={()=>{const a=[1,2]; guard(a[0]); op(a[0]);}}/>
    <button onClick={()=>{const a=[1,2]; guard(a); a.reverse(); op(a);}}/>
    <button onClick={()=>{const o={x:1}; guard(o.x); <div o={o}/>; op(o.x);}}/>
    <button onClick={()=>{const o={x:1}; guard(o.x); <>{o}</>; op(o.x);}}/>
    <button onClick={()=>{const o={__proto__:{get C(){this.x=2;return ()=>0}},x:1};guard(o.x);<o.C value={op(o.x)}/>}}/>
    <button onClick={()=>{const o={x:1},p={get y(){o.x=2;return 0}};guard(o.x);<div {...p} value={op(o.x)}/>}}/>
    <button onClick={()=>{const o={x:1},React={get createElement(){o.x=2;return ()=>0}};guard(o.x);<div value={op(o.x)}/>}}/>
</>; }"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check property identity", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut query = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
    query.argument_binding = Some(ArgumentBinding::new(0,0));
    for hit in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
            format!("{:02} {:?}", hit.range().start_line, hit.outcome())));
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "04 Unknown",
            "05 Unknown",
            "06 Unknown",
            "07 Unknown",
            "08 Unknown",
            "09 Unknown",
            "10 Unknown",
            "11 Covered",
            "12 Covered",
            "13 Unknown",
            "14 Unknown",
            "15 Unknown",
            "16 Unknown",
            "17 Unknown"
        ]
    );
}

#[test]
fn a_possible_reflect_write_cannot_hide_an_inherited_target() {
    let source = r#"import { save } from "pkg";
function localGuard() {}
function original() {}
export function later(){ const c=Object.create({run:original}); c.run(); save(); Reflect.set(c,"run",localGuard); }
export function conditional(flag){ const c=Object.create({run:original}); if(flag) Reflect.set(c,"run",localGuard); c.run(); save(); }
export function failed(){ const c=Object.create(Object.freeze({run:original})); Reflect.set(c,"run",localGuard); c.run(); save(); }
export function method(){ class C { run(){} } const c=new C(); c.run(); save(); Reflect.set(c,"run",localGuard); }
"#;
    let report = check_report(source, &[], EDGE_RULE);
    for line in 4..=7 {
        let row: Vec<_> = diagnostics_for_rule(&report, "local/boundary")
            .into_iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        assert!(
            row.contains(&"localGuard Conservative PointsTo"),
            "{line} {row:?}"
        );
        assert!(
            !row.iter()
                .any(|message| message.starts_with("localGuard Exact")),
            "{line} {row:?}"
        );
        if line != 7 {
            assert!(
                row.contains(&"original Conservative PointsTo"),
                "{line} {row:?}"
            );
        }
    }
    assert_eq!(
        guard_results(source),
        ["04 Unknown", "05 Unknown", "06 Unknown", "07 Unknown"]
    );
}

#[test]
fn expression_results_can_differ_from_property_reads_and_suspended_operands() {
    let calls = check_rule(
        r#"function op(x) {}
function guard(x) {}
export function setter(){const o={set p(v){},get p(){return 1}}; guard(o.p=2); op(o.p);}
export function rebound(){let o={p:1}; guard(o.p=(o={p:2},3)); op(o.p);}
export function converted(){const x=new Uint8Array(1); guard(x[0]=256); op(x[0]);}
export function prefix(){const x=new Uint8Array([255]); guard(++x[0]); op(x[0]);}
export async function fulfilled(){const x=Promise.resolve(2); guard(x); op(await x);}
export async function awaited(){const x=Promise.resolve(2); guard(await x); op(x);}
export function* send(){const x=2; guard(yield x); op(x);}
export function* resume(){const x=2; guard(x); op(yield x);}
export function* test(){const x=2; switch(1){default:op(yield x);break; case guard(x):break;}}
export function local(){let x=1; guard(x=2); op(x);}
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Compare expression results", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut query = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
    query.argument_binding = Some(ArgumentBinding::new(0,0));
    for hit in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
            format!("{:02} {:?}", hit.range().start_line, hit.outcome())));
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Unknown",
            "04 Unknown",
            "05 Unknown",
            "06 Unknown",
            "07 Unknown",
            "08 Unknown",
            "09 Unknown",
            "10 Unknown",
            "11 Unknown",
            "12 Covered"
        ]
    );
}

#[test]
fn deleting_an_own_method_can_expose_a_different_target() {
    let calls = edges(
        r#"function direct() {} function computed() {} function optional() {}
function reflected() {} function stable() {} function inherited() {}
export function App() { return <button onClick={()=>{
    const a={run:direct}; delete a.run; Object.setPrototypeOf(a,{run:inherited}); a.run();
    const b={run:computed}; delete b["run"]; b.run();
    const c={run:optional}; delete c?.run; c.run();
    const d={run:reflected}; const remove=Reflect.deleteProperty; remove(d,"run"); d.run();
    const e={run:stable,other:direct}; delete e.other; e.run();
}}/>; }"#,
        &[],
    );
    for name in ["direct", "computed", "optional", "reflected"] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.contains(&"stable Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn named_default_declarations_keep_their_live_export_binding() {
    let calls = edges(
        r#"import fn, {swap} from "./functions";
import C, {replace} from "./classes";
import fixed from "./fixed";
export function App() { return <button onClick={()=>{
    swap(); fn(); replace(); new C(); fixed();
}}/>; }"#,
        &[
            (
                "functions.js",
                "export default function original(){} function replacement(){} export function swap(){original=replacement;}",
            ),
            (
                "classes.js",
                "export default class Initial{} class Later{} export function replace(){Initial=Later;}",
            ),
            ("fixed.js", "export default function unchanged(){}"),
        ],
    );
    for name in ["original", "replacement", "Initial", "Later"] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
    assert!(
        calls.contains(&"unchanged Exact PointsTo".to_owned()),
        "{calls:?}"
    );
}

#[test]
fn later_numeric_descriptors_do_not_prove_an_inherited_call_was_a_guard() {
    let source = r#"import { save } from "pkg";
function localGuard() {}
function original() {}
export function big(){const c=Object.create({[1e20]:original}); c[1e20](); save(); Object.defineProperty(c,1e20,{value:localGuard});}
export function reflect(){const c=Object.create({[1e20]:original}); c[1e20](); save(); Reflect.defineProperty(c,1e20,{value:localGuard});}
export function index(){const c=Object.create({0:original}); c[0](); save(); Object.defineProperty(c,0,{value:localGuard});}
"#;
    let report = check_report(source, &[], EDGE_RULE);
    for line in 4..=6 {
        let row: Vec<_> = diagnostics_for_rule(&report, "local/boundary")
            .into_iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        for name in ["original", "localGuard"] {
            assert!(
                row.contains(&format!("{name} Conservative PointsTo").as_str()),
                "{line} {row:?}"
            );
            assert!(
                !row.iter()
                    .any(|message| message.starts_with(&format!("{name} Exact"))),
                "{line} {row:?}"
            );
        }
    }
    assert_eq!(
        guard_results(source),
        ["04 Unknown", "05 Unknown", "06 Unknown"]
    );
}

#[test]
fn getters_inherited_writers_and_shallow_copies_can_change_indexed_targets() {
    let calls = edges(
        r#"function getter() {} function dynamic() {} function extra() {} function spread() {}
function rest() {} function deleted() {} function fresh() {} function inherited() {}
export function App() { return <>
    <button onClick={()=>{const a=[getter]; const o={get write(){return Reflect.set}}; o.write(a,0,fresh); a[0]()}}/>
    <button onClick={()=>{const a=[dynamic]; const o={__proto__:{write:Reflect.set}}; let k="write"; o[k](a,0,fresh); a[0]()}}/>
    <button onClick={()=>{const a=[extra]; const b={tag:1}; const box={b}; box.b.items=a; const c={...b}; c.items.fill(fresh); a[0]()}}/>
    <button onClick={()=>{const a=[spread]; const b={get items(){return a}}; const c={...b}; c.items.fill(fresh); a[0]()}}/>
    <button onClick={()=>{const a=[rest]; const b={get items(){return a}}; const {...c}=b; c.items.fill(fresh); a[0]()}}/>
    <button onClick={()=>{const a=[deleted]; Object.setPrototypeOf(a,{0:inherited}); delete a[0]; a[0]()}}/>
</>; }"#,
        &[],
    );
    for name in [
        "getter",
        "dynamic",
        "extra",
        "spread",
        "rest",
        "deleted",
        "inherited",
    ] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
}

#[test]
fn bound_arguments_respect_lexical_scope_spreads_and_repeated_reads() {
    let calls = check_rule(
        r#"function guard(x,y) {}
function op(x,y) {}
export function shadow(x){try{throw 2}catch(x){guard(x)}op(x)}
export function block(){let x=1;{let x=2;guard(x)}op(x)}
export function caught(x){try{throw {x:2}}catch({x}){guard(x)}op(x)}
export function local(x){try{throw 0}catch{const [x]=[2];guard(x)}op(x)}
export function changed(x){try{throw 0}catch(x){function change(){x=2} guard(x);change();op(x)}}
export function same(x){try{throw 2}catch(x){guard(x);op(x)}}
export function outer(x){guard(x);try{throw 0}catch(x){}op(x)}
export function remove(){const x={p:1};try{throw 0}catch{guard(x.p)} delete x?.p;op(x.p)}
export function pattern(){let x=[2];try{throw 0}catch{guard([x]=x)}op(x)}
export function spreadGuard(){let x=1;try{throw 0}catch{guard(...[0,2],x)}op(0,x)}
export function spreadEvent(){let x=1;guard(0,x);op(...[0,2],x)}
export function getter(){let n=0,x={get p(){return ++n}};try{throw 0}catch{guard(x.p)}op(x.p)}
export function installed(){const x={p:1};Object.defineProperty(x,"p",{get(){return Math.random()}});guard(x.p);op(x.p)}
export async function waiting(){const x={p:1};guard(x.p);await 0;op(x.p)}
export function* yielding(){const x={p:1};guard(x.p);yield;op(x.p)}
export async function later(){const x={p:1};guard(x.p);op(x.p);await 0}
export function plain(){const x={p:1};try{throw 0}catch{guard(x.p)}op(x.p)}
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check scope and argument identity", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for position in 0..=1 {
        let mut query = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
        query.max_paths = 32;
        query.argument_binding = Some(ArgumentBinding::new(position,position));
        for hit in control.guard_outcomes(query) {
            let line = hit.range().start_line;
            if matches!(line, 12 | 13) == (position == 1) {
                ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
                    format!("{line:02} {:?}", hit.outcome())));
            }
        }
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Unknown",
            "04 Unknown",
            "05 Unknown",
            "06 Unknown",
            "07 Unknown",
            "08 Covered",
            "09 Covered",
            "10 Unknown",
            "11 Unknown",
            "12 Unknown",
            "13 Unknown",
            "14 Unknown",
            "15 Unknown",
            "16 Unknown",
            "17 Unknown",
            "18 Covered",
            "19 Covered",
        ]
    );
}

#[test]
fn assignments_after_a_read_or_in_a_branch_preserve_inherited_methods() {
    let source = r#"import { save } from "pkg";
function localGuard() {} function original() {}
export function later(){const o=Object.create({run:original}); o.run(); o.run=localGuard; save()}
export function alias(){const o=Object.create({run:original}), b=o; o.run(); b.run=localGuard; save()}
export function conditional(flag){const o=Object.create({run:original}); if(flag)o.run=localGuard; o.run(); save()}
export function numeric(){const o=Object.create({[1e20]:original}); o[1e20](); o[1e20]=localGuard; save()}
export function method(){class C{run(){}} const o=new C(); o.run(); o.run=localGuard; save()}
export function nested(){const o=Object.create({run:original});function install(){o.run=localGuard}o.run();install();save()}
export function parameter(){const o=Object.create({run:original});function install(t){t.run=localGuard}o.run();install(o);save()}
export function reader(){const o=Object.create({run:original});read(o);o.run=localGuard;function read(t){t.run()}}
export function readonly(){return <button onClick={()=>{const o=Object.create(Object.create(null,{run:{value:original}}));o.run=localGuard;o.run();save()}}/>}
export function frozen(){const o=Object.create(Object.freeze({run:original}));o.run=localGuard;o.run();save()}
export function defined(){const o=Object.create(Object.defineProperty({},'run',{value:original}));o.run=localGuard;o.run();save()}
export function writable(){const p={run:original};const o=Object.create(p);o.run=localGuard;o.run();save()}
export function App(){return <div/>}
"#;
    let report = check_report(source, &[], EDGE_RULE);
    for line in 3..=13 {
        let row: Vec<_> = diagnostics_for_rule(&report, "local/boundary")
            .into_iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        assert!(
            row.contains(&"localGuard Conservative PointsTo"),
            "{line} {row:?}"
        );
        assert!(
            !row.iter()
                .any(|message| message.starts_with("localGuard Exact")),
            "{line} {row:?}"
        );
        if line != 7 {
            assert!(
                row.contains(&"original Conservative PointsTo"),
                "{line} {row:?}"
            );
        }
    }
    assert_eq!(
        guard_results(source),
        [
            "03 Unknown",
            "04 Unknown",
            "05 Unknown",
            "06 Unknown",
            "07 Unknown",
            "08 Unknown",
            "09 Unknown",
            "11 Unknown",
            "12 Unknown",
            "13 Unknown",
            "14 Covered",
        ]
    );
}

#[test]
fn dynamic_reads_forward_writers_and_the_objects_they_mutate() {
    let source = r#"import {save} from "pkg";
function localGuard(){} function fresh(){}
export function reflect(){const a=[localGuard,fresh],o={a}; Reflect.get(o,"a").reverse(); a[0](); save()}
export function keys(){const a=[localGuard,fresh],o={a}; for(const k of Object.keys(o))o[k].reverse(); a[0](); save()}
export function getter(){const a=[localGuard],o={get write(){return Reflect.set}};let k="write";o[k](a,0,fresh);a[0]();save()}
export function inherited(){const a=[localGuard],o=Object.create({get write(){return Reflect.set}});let k="write";o[k](a,0,fresh);a[0]();save()}
export function rest(){const a=[localGuard],o={write:Reflect.set};let k="write";const {...c}=o;c[k](a,0,fresh);a[0]();save()}
export function extracted(){const a=[localGuard],o={write:Reflect.set};let k="write";const set=o[k];set(a,0,fresh);a[0]();save()}
export function reflectedWriter(){const a=[localGuard],o={write:Reflect.set};let k="write";const set=Reflect.get(o,k);set(a,0,fresh);a[0]();save()}
export function extractedArray(){const a=[localGuard,fresh],o={a};let k="a";const b=o[k];b.reverse();a[0]();save()}
export function alias(){const a=[localGuard,fresh],o={a};const get=Reflect.get; get(o,"a").reverse();a[0]();save()}
export function destructured(){const a=[localGuard,fresh],o={a};const {get}=Reflect;get(o,"a").reverse();a[0]();save()}
export function indexed(){const a=[localGuard],o={a};let k="a";o[k][0]=fresh;a[0]();save()}
export function App(){return <div/>}
"#;
    let report = check_report(source, &[], EDGE_RULE);
    for line in 3..=13 {
        let row: Vec<_> = diagnostics_for_rule(&report, "local/boundary")
            .into_iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        assert!(
            row.contains(&"localGuard Conservative PointsTo"),
            "{line} {row:?}"
        );
        assert!(
            !row.iter()
                .any(|message| message.starts_with("localGuard Exact")),
            "{line} {row:?}"
        );
    }
    // Isolate the control from other writes on the same computed key.
    let stable = edges(
        r#"function localGuard(){}
export function unrelated(){const a=[localGuard],o={a};let k="a";o[k].tag=1;a[0]()}
export function App(){return <div/>}"#,
        &[],
    );
    assert!(
        stable
            .iter()
            .any(|edge| edge == "localGuard Exact PointsTo"),
        "{stable:?}"
    );
    let answers = guard_results(source);
    assert_eq!(answers.len(), 11);
    assert!(
        answers.iter().all(|answer| answer.ends_with("Unknown")),
        "{answers:?}"
    );
}

#[test]
fn argument_identity_checks_declarations_dominating_values_and_implicit_calls() {
    let calls = check_rule(
        r#"function guard(p,x){if(x)x.p=2; if(this)this.p=2} function op(x){}
export function redeclare(){var x=1; try{throw 0}catch(x){var x=2;guard(x)}op(x)}
export function inner(){let x=1;guard(x);try{throw 0}catch{function x(){};op(x)}}
export function hoisted(){let x=1;guard(x);try{throw 0}catch{op(x);function x(){}}}
export function constructor(){let x=1;guard(x);try{throw 0}catch{class x{};op(x)}}
export function conditional(){let n=0,x={get p(){return ++n}};if(n)x={p:1};try{throw 0}catch{guard(x.p)}op(x.p)}
export function accessor(){const a=[1,2],y={get change(){a.reverse()}};try{throw 0}catch{guard(a[0])}y.change;op(a[0])}
export function assign(){const a=[1,2],y={get change(){Object.assign(a,{0:2})}};try{throw 0}catch{guard(a[0])}y.change;op(a[0])}
export function coerce(){const a=[1,2],y={valueOf(){Reflect.set(a,0,2);return 1}};try{throw 0}catch{guard(a[0])}+y;op(a[0])}
export function stable(){const x={p:1};try{throw 0}catch{guard(x.p)}op(x.p)}
export function restored(){let x=1;guard(x);try{throw 0}catch{class x{}}op(x)}
let shared; const external={get change(){shared.p=2},valueOf(){shared.p=2;return 0}};
export function argument(){const x={p:1};try{throw 0}catch{guard(x.p,x)}op(x.p)}
export function method(){const x={p:1,guard};try{throw 0}catch{x.guard(x.p)}op(x.p)}
export function getter(){const x={p:1};shared=x;try{throw 0}catch{guard(x.p)}external.change;op(x.p)}
export function conversion(){const x={p:1};shared=x;try{throw 0}catch{guard(x.p)}+external;op(x.p)}
export function lateAlias(){const x={p:1};guard(x.p);shared=x;external.change;op(x.p)}
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check identity across lexical scopes", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut query = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
    query.argument_binding = Some(ArgumentBinding::new(0,0));
    for hit in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
            format!("{:02} {:?}", hit.range().start_line, hit.outcome())));
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "02 Unknown",
            "03 Unknown",
            "04 Unknown",
            "05 Unknown",
            "06 Unknown",
            "07 Unknown",
            "08 Unknown",
            "09 Unknown",
            "10 Covered",
            "11 Covered",
            "13 Unknown",
            "14 Unknown",
            "15 Unknown",
            "16 Unknown",
            "17 Unknown"
        ]
    );
}

#[test]
fn reflective_reads_and_destructuring_retain_mutable_aliases_in_handlers() {
    let source = r#"import {save} from "pkg";
function localGuard(){} function fresh(){}
export function App(){return <>
<button onClick={()=>{const a=[localGuard,fresh],o={get a(){return this.items}};Reflect.get(o,"a",{items:a}).reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={a};Reflect.get(...[o,"a"],"junk").reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={a},args=[o,"a"];Reflect.get(...args,"junk").reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={a};const get=Reflect.get.bind(null,o);get("a").reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];const [,...b]=[1,a];b[0].reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],items=[1,a];let b;[,...b]=items;b[0].reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];let k="a";const {[k]:b}={a};b.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard];let k="w",w;({[k]:w}={w:Reflect.set});w(a,0,fresh);a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];const {...c}={a};Object.values(c)[0].reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];const s={get a(){return a}};Object.entries(s)[0][1].reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={a};Reflect.apply(Reflect.get,null,[o,"a"]).reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={a},h=[];h.push(Reflect.get.bind(null,o));h[0]("a").reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={get a(){return this}};let k="a";Reflect.get(o,k,a).reverse();a[0]();save()}}/>
</>}
"#;
    assert_uncertain_handler_guards(source, 4..=16);
}

#[test]
fn nested_reads_keep_mutations_of_computed_and_enumerated_values() {
    let source = r#"import {save} from "pkg";
function localGuard(){} function fresh(){}
export function App(){return <>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}};let k="sub";Reflect.get(o,k).a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={get key(){return this.sub}};let k="key";Reflect.get(o,k,{sub:{a}}).a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}},f=Reflect.get.bind(null,o,"sub");const box={f};box.f().a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={get arr(){return {a}}};Object.entries(o)[0][1].a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={nested:{a}};const {...r}=o;Object.values(r)[0].a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}};let k="sub";const {[k]:{a:b}}=o;b.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}};Reflect.get(o,"sub").a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}};let k="sub";const t=Reflect.get(o,k),box={t};box.t.a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}};let k="sub";const box=[Reflect.get(o,k)];box[0].a.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}};let k="sub";Object.entries(o[k])[0][1].reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh],o={sub:{a}};let k="sub";const t={...o[k]};t.a.reverse();a[0]();save()}}/>
</>}
"#;
    assert_uncertain_handler_guards(source, 4..=14);
    for effect in ["t.a.tag=1", "const b=[...t.a];b.reverse()"] {
        let control = format!(
            r#"function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{const a=[localGuard,fresh],o={{sub:{{a}}}};let k="sub";const t=o[k];{effect};a[0]()}}}}/>}}"#
        );
        let row = edges(&control, &[]);
        assert!(
            row.iter().any(|edge| edge == "localGuard Exact PointsTo"),
            "{effect} {row:?}"
        );
    }
}

fn assert_uncertain_handler_guards(source: &str, lines: std::ops::RangeInclusive<u16>) {
    let expected = lines
        .clone()
        .map(|line| format!("{line:02} Unknown"))
        .collect::<Vec<_>>();
    let report = check_report(source, &[], EDGE_RULE);
    for line in lines {
        let row: Vec<_> = diagnostics_for_rule(&report, "local/boundary")
            .into_iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        assert!(
            row.contains(&"localGuard Conservative PointsTo"),
            "{line} {row:?} {source}"
        );
        assert!(
            !row.iter()
                .any(|message| message.starts_with("localGuard Exact")),
            "{line} {row:?} {source}"
        );
    }
    assert_eq!(guard_results(source), expected);
}

#[test]
fn guard_proofs_respect_disjoint_bindings_deletion_and_finally_continuations() {
    let calls = check_rule(
        r#"function guard(x){return x} function op(x){} function checked(){}
export function later(){try{throw 1}catch(x){guard(x)}let x;op(x)}
export function laterVar(){try{throw 1}catch(x){guard(x)}var x;op(x)}
export function siblings(){{let x=1;guard(x)}{let x;op(x)}}
export function discarded(){try{throw 0}catch{let e=guard(1)}let e;if(e!=null)return;checked()}
export function inherited(){let n=0;const proto={get p(){return ++n}},x={__proto__:proto,p:1};delete x.p;try{throw 0}catch{guard(x.p)}op(x.p)}
export function optional(){let n=0;const proto={get p(){return ++n}},x={__proto__:proto,p:1};delete x?.p;try{throw 0}catch{guard(x.p)}op(x.p)}
export function getter(){const x={p:1},y={get q(){delete x?.p}};try{throw 0}catch{guard(x.p)}y.q;op(x.p)}
export function coerce(){const x={p:1},y={valueOf(){delete x?.p;return 0}};try{throw 0}catch{guard(x.p)}+y;op(x.p)}
export function stable(){const x={p:1};try{throw 0}catch{guard(x.p)}op(x.p)}
export function empty(){const e=guard(1);try{if(e!=null)return}finally{}checked()}
export function logging(){const e=guard(1);try{if(e!=null)return}finally{console.log("done")}checked()}
export function early(){const e=guard(1);if(e!=null)return;checked()}
export function always(){const e=guard(1);try{if(e!=null)return}finally{checked()}}
export function failure(){const e=guard(1);if(e!=null){checked();return}}
export function wrapped(){const e=guard(1);if(e!=null)return;try{checked()}finally{}}
export function closure(){let e=guard(1);try{throw 0}catch{function clear(){e=null}clear()}if(e!=null)return;checked()}
export function accessor(){let e=guard(1);try{throw 0}catch{const o={get x(){e=null}};o.x}if(e!=null)return;checked()}
export function initializer(){let e=guard(1);try{throw 0}catch{class C{static{e=null}}}if(e!=null)return;checked()}
export function separate(){let e=guard(1);try{throw 0}catch{function clear(){let e=null}clear()}if(e!=null)return;checked()}
export function arm(){let x=1;switch(0){case 0:guard(x);break;default:function x(){}return}op(x)}
export function discriminant(){let x=1;switch(guard(x)){case 1:break;default:function x(){}return}op(x)}
export function inheritedKey(){let n=0;const x={__proto__:{get __proto__(){return ++n}}};try{throw 0}catch{guard(x.__proto__)}op(x.__proto__)}
export function ownKey(){const x={["__proto__"]:1};try{throw 0}catch{guard(x.__proto__)}op(x.__proto__)}
export function evaluated(){let e=guard(1);eval("e=null");if(e!=null)return;checked()}
export function catchEval(){let e=guard(1);try{throw 0}catch{eval("e=null")}if(e!=null)return;checked()}
export function nestedEval(){let e=guard(1);try{throw 0}catch{function clear(){eval("e=null")}clear()}if(e!=null)return;checked()}
export function key(){let x=1;guard(x);try{throw 0}catch{const o={};o[(()=>x=2)()]=0}op(x)}
export function update(){let x=1;guard(x);try{throw 0}catch{const o={};o[(()=>x=2)()]++}op(x)}
export function loop(){let x=1;guard(x);try{throw 0}catch{const o={};for(o[(()=>x=2)()] of [0]){}}op(x)}
export function assigned(){let e=guard(1);try{throw 0}catch{const o={};o[(()=>e=null)()]=0}if(e!=null)return;checked()}
export function swallowed(){let e;switch(0){case 0:try{e=guard(1)}catch{}break;default:return}if(e!=null)return;checked()}
export function exits(){let e;try{e=guard(1)}catch{return}if(e!=null)return;checked()}
export function testWrite(n){let e=guard(1);switch(n){default:if(e!=null)return;checked();break;case (e=null,1):break}}
export function testEval(n){let e=guard(1);switch(n){default:if(e!=null)return;checked();break;case (eval("e=null"),1):break}}
export function sibling(){let x=1;function mutate(){eval("x=2")}function f(){guard(x);mutate();op(x)}f()}
export function siblingGetter(){let x=1;const o={get y(){eval("x=2")}};function f(){guard(x);o.y;op(x)}f()}
export function separateLocal(){let x=1;function mutate(){eval("x=2")}function f(){let x=0;guard(x);mutate();op(x)}f()}
export function separateCase(n){let e=guard(1);switch(n){default:if(e!=null)return;checked();break;case 1:e=null;break}}
function fresh(){}
export function replaced(){return <button onClick={()=>{const x=1,o={"\0symbol":guard};Object.defineProperty(o,"\0symbol",{value:fresh});const e=o["\0symbol"](x);op(x);if(e!=null)return;checked()}}/>}
export function otherKey(){return <button onClick={()=>{const x=1,o={"\0symbol":guard};Object.defineProperty(o,Symbol.iterator,{value:fresh});const e=o["\0symbol"](x);op(x);if(e!=null)return;checked()}}/>}
export function inherited(){return <button onClick={()=>{const x=1,a=[guard,fresh],k="a",q=Object.create({get [k](){return this.x}});q.x=a;q.a.reverse();const e=a[0](x);op(x);if(e!=null)return;checked()}}/>}
export function copied(){return <button onClick={()=>{const x=1,a=[guard,fresh],k="a",{...r}={[k]:{get(){return this.x}}},q=Object.create(Object.create(null,r));q.x=a;q.a.reverse();const e=a[0](x);op(x);if(e!=null)return;checked()}}/>}
export function local(){const o={};o.e=guard(1);if(o.e!=null)return;checked()}
export function setter(){const o={set e(v){}};o.e=guard(1);if(o.e!=null)return;checked()}
export function alias(){const o={},p=o;o.e=guard(1);p.e=null;if(o.e!=null)return;checked()}
export function ignored(){const o={};o.e=guard(1);if(o.other!=null)return;checked()}
export function optionalTest(){const o={};o.e=guard(1);if(o?.e!=null)return;checked()}
export function optionalKey(){const o={};o.e=guard(1);if(o?.["e"]!=null)return;checked()}
export function optionalOther(){const o={};o.e=guard(1);if(o?.other!=null)return;checked()}
export function readonly(){return <button onClick={()=>{const x=1;const o=Object.create(Object.create(null,{f:{value:fresh}}));o.f=guard;const e=o.f(x);op(x);if(e!=null)return;checked()}}/>}
export function setterArg(){return <button onClick={()=>{const x=1,a=[guard,fresh],o=Object.create({set p(v){v.reverse()}});o.p=a;const e=a[0](x);op(x);if(e!=null)return;checked()}}/>}
export function setterThis(){return <button onClick={()=>{const x=1,a=[guard,fresh],o=Object.create({set p(v){this.a.reverse()}});o.a=a;o.p=1;const e=a[0](x);op(x);if(e!=null)return;checked()}}/>}
export function setterCall(){return <button onClick={()=>{const x=1,a=[guard,fresh],o=Object.create({set p(get){get().reverse()}});o.p=()=>a;const e=a[0](x);op(x);if(e!=null)return;checked()}}/>}
export function enumBind(x){guard(x);enum E{A=(x=2)}op(x)}
export function enumError(x){let e=guard(x);enum E{A=(e=null,0)}if(e!=null)return;checked()}
"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check identity and error paths", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut bound = GuardQuery::new(EventPattern::call("op"), GuardPattern::call_any(["guard"]));
    bound.argument_binding = Some(ArgumentBinding::new(0,0));
    let mut checked = GuardQuery::new(EventPattern::call("checked"), GuardPattern::call_any(["guard"]));
    checked.require_checked_error = true;
    for mut query in [bound, checked] {
        query.max_paths = 64;
        for hit in control.guard_outcomes(query) {
            ctx.report(Diagnostic::info(ctx.rule_id(), hit.file(), hit.range(),
                format!("{:02} {:?}", hit.range().start_line, hit.outcome())));
        }
    }
    Ok(())
}
"#,
    );
    assert_eq!(
        calls,
        [
            "02 Unknown",
            "03 Unknown",
            "04 Unknown",
            "05 Violation",
            "06 Unknown",
            "07 Unknown",
            "08 Unknown",
            "09 Unknown",
            "10 Covered",
            "11 Unknown",
            "12 Unknown",
            "13 Covered",
            "14 Violation",
            "15 Violation",
            "16 Covered",
            "17 Unknown",
            "18 Unknown",
            "19 Unknown",
            "20 Covered",
            "21 Unknown",
            "22 Covered",
            "23 Unknown",
            "24 Covered",
            "25 Unknown",
            "26 Unknown",
            "27 Unknown",
            "28 Unknown",
            "29 Unknown",
            "30 Unknown",
            "31 Unknown",
            "32 Unknown",
            "33 Covered",
            "34 Unknown",
            "35 Unknown",
            "36 Unknown",
            "37 Unknown",
            "38 Covered",
            "39 Covered",
            "41 Unknown",
            "41 Unknown",
            "42 Covered",
            "42 Covered",
            "43 Unknown",
            "43 Unknown",
            "44 Unknown",
            "44 Unknown",
            "45 Unknown",
            "46 Unknown",
            "47 Unknown",
            "48 Violation",
            "49 Unknown",
            "50 Unknown",
            "51 Violation",
            "52 Unknown",
            "52 Unknown",
            "53 Unknown",
            "53 Unknown",
            "54 Unknown",
            "54 Unknown",
            "55 Unknown",
            "55 Unknown",
            "56 Unknown",
            "57 Unknown",
        ]
    );
}

#[test]
fn mutations_on_unknown_receivers_can_move_escaped_array_elements() {
    // Separate scans keep one unknown receiver from masking a missed effect
    // of another method in the same package.
    let handler = |statement: &str| {
        format!(
            r#"import {{mystery, save}} from "pkg";
function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const a=[localGuard,fresh],o={{a}};{statement};a[0]();save()
}}}}/>}}"#
        )
    };
    for statement in [
        "mystery(a).unshift(fresh)",
        "const b=mystery(a);b.fill(fresh)",
        "Array.prototype.reverse.call(mystery(a))",
        "Reflect.apply(Array.prototype.reverse,mystery(a),[])",
        r#"Object.getOwnPropertyDescriptor(Array.prototype,"reverse").value.call(a)"#,
        r#"const {value:move}=Reflect.getOwnPropertyDescriptor(Array.prototype,"reverse");Reflect.apply(move,a,[])"#,
        "Object.getOwnPropertyDescriptors(Array.prototype).reverse.value.call(a)",
        "const read=Object.getOwnPropertyDescriptors;read(Array.prototype).reverse.value.call(a)",
        "const read=Object.getOwnPropertyDescriptors;({...read(Array.prototype)}).reverse.value.call(a)",
        "const read=Object.getOwnPropertyDescriptors;Object.assign({},read(Array.prototype).reverse).value.call(a)",
        "const read=Object.getOwnPropertyDescriptors;Object.create(read(Array.prototype)).reverse.value.call(a)",
        "Object.getOwnPropertyDescriptors.call(Object,Array.prototype).reverse.value.call(a)",
        "const r={read:Object.getOwnPropertyDescriptor};r.read(Array.prototype,'reverse').value.call(a)",
        "const {reverse:{value:move}}=Object.getOwnPropertyDescriptors(Array.prototype);move.call(a)",
        "const d={...Object.getOwnPropertyDescriptors(Array.prototype)};d.reverse.value.call(a)",
        "const d=Object.values(Object.getOwnPropertyDescriptors(Array.prototype));d.find(x=>x.value===[].reverse).value.call(a)",
        r#"Object.getOwnPropertyDescriptor(o,"a").value.reverse()"#,
        r#"let v="value";Object.getOwnPropertyDescriptor(o,"a")[v].reverse()"#,
        r#"let v="value";Object.getOwnPropertyDescriptor(o,"a")[v].length=0;a.push(fresh)"#,
        r#"Object.values(Object.getOwnPropertyDescriptor(o,"a"))[0].reverse()"#,
        r#"let i=0;Object.getOwnPropertyDescriptor(o,"a").value[i]=fresh"#,
        r#"let i=0;Reflect.set(Object.getOwnPropertyDescriptor(o,"a").value,i,fresh)"#,
        "let i=0;mystery(a)[i]=fresh",
        r#"Object.fromEntries([["a",a]]).a.reverse()"#,
        r#"Object.groupBy([a],()=>"x").x[0].reverse()"#,
        r#"Map.groupBy([a],()=>"x").get("x")[0].reverse()"#,
        "[a].with(0,a)[0].reverse()",
        // A method called slice can also return its receiver.
        "a.slice=()=>a;mystery(a).slice().reverse()",
        "try{mystery(a)}catch(e){e.reverse()}",
        "try{mystery(a)}catch({x}){x.reverse()}",
        "mystery(a);globalThis.g.reverse()",
        "mystery(a);window.g.reverse()",
        "mystery(a);g.reverse()",
        "function* g(){const x=yield;x.reverse()}const it=g();it.next();mystery(a,it)",
        "async function* g(){const x=yield;x.reverse()}const it=g();it.next();mystery(a,it)",
        "mystery(a,function(){arguments[0].reverse()})",
        r#"const px=new Proxy({},{get(){return a}});let k="x";px[k].reverse()"#,
    ] {
        let row = edges(&handler(statement), &[]);
        assert!(
            row.iter().any(|e| e == "localGuard Conservative PointsTo")
                && !row.iter().any(|e| e.starts_with("localGuard Exact")),
            "{statement} {row:?}"
        );
    }
    assert_eq!(
        guard_results(&handler("mystery(a).reverse()")),
        ["04 Unknown"]
    );
    for statement in [
        "mystery(a)",
        "mystery([]).reverse()",
        "mystery(a);const b=[];b.reverse()",
        "mystery(a).push(fresh)",
        "mystery(a);const b=[...a];b.reverse()",
    ] {
        let row = edges(&handler(statement), &[]);
        assert!(
            row.iter().any(|e| e == "localGuard Exact PointsTo"),
            "{statement} {row:?}"
        );
    }
}

#[test]
fn a_descriptor_does_not_become_the_receiver_of_its_getter() {
    let source = r#"function visit() {}
function first() { return this.get() }
function second() { return this.get() }
const api = module.exports = {};
api.get = visit;
function install(o, key, get) { Object.defineProperty(o, key, {get}) }
install(api, "first", first);
install(api, "second", second);
function run() { return api.first + api.second }"#;
    let report = check_report("", &[("api.js", source)], EDGE_RULE);
    let hits = diagnostics_for_rule(&report, "local/boundary");
    for line in [2, 3] {
        let calls = hits
            .iter()
            .filter(|hit| hit["range"]["start_line"] == line)
            .map(|hit| hit["message"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(calls, ["visit Conservative PointsTo"]);
    }
}

#[test]
fn computed_reads_only_follow_prototypes_the_receiver_can_inherit() {
    for (prototype, holder, expected) in [
        ("Array", "{data:{}}", "Exact"),
        ("Function", "{data:{}}", "Exact"),
        ("Array", "[]", "Conservative"),
        ("Function", "()=>{}", "Conservative"),
        ("Object", "{data:{}}", "Conservative"),
    ] {
        let source = format!(
            r#"function stable() {{}} function other() {{}}
export const api = {{}}; api.run = stable;
export function run(key, name) {{
    {prototype}.prototype[key] = api;
    const holder = {holder};
    holder[name][key] = other;
    api.run();
}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.contains(&format!("stable {expected} PointsTo")),
            "{source} {calls:?}"
        );
    }
}

#[test]
fn copying_known_data_does_not_replace_unrelated_methods() {
    for statement in [
        "api.length=0",
        "Array.prototype.reverse.call(api)",
        "const box={value:api}; box[key].length=3",
        "const box={value:api}; Array.prototype.reverse.call(box[key])",
        "Object.assign(api,{tag:1})",
        "Object.assign(api,{})",
        "Object.defineProperty(Array.prototype,key,{get(){return input}})",
        "Object.defineProperty(Function.prototype,key,{set(v){}})",
        "Array.prototype[key]=42",
        "Function.prototype[key]=42",
        "const p=Array.prototype; p.pop()",
        "const p=Array.prototype; p[key]=input[key]",
    ] {
        let calls = edges(
            &format!(
                "function stable(){{}} export const api={{}}; api.run=stable; export function main(key,input){{{statement};api.run()}}"
            ),
            &[],
        );
        assert!(
            calls.iter().any(|e| e == "stable Exact PointsTo"),
            "{statement} {calls:?}"
        );
    }
    let calls = edges(
        "function old(){} function fresh(){} const api={run:old}; Object.assign(api,{run:fresh});api.run()",
        &[],
    );
    assert!(
        calls.iter().any(|e| e == "fresh Conservative PointsTo"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|e| e == "old Exact PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn unrelated_outside_writes_preserve_instance_and_factory_methods() {
    let rows = edges(
        r#"import {send, read} from "pkg";
class Recorder { record() {} }
function context() { return { format: (id) => String(id) } }
export function run(key) {
    const recorder = new Recorder(), contextValue = context()
    send(recorder, contextValue)
    read({})[key] = () => {}
    recorder.record()
    contextValue.format(1)
}"#,
        &[],
    );
    assert!(
        rows.iter()
            .any(|row| row == "Recorder.record Exact PointsTo"),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.starts_with("<polint:anonymous:") && row.ends_with(" Exact PointsTo")),
        "{rows:?}"
    );
}

#[test]
fn writes_through_helper_parameters_keep_returned_instance_aliases_open() {
    for (target, call, tier) in [
        ("DEFAULT", "patch(registry.primary, 'send')", "Conservative"),
        ("0", "patch(registry.primary, 'send')", "Conservative"),
        ("DEFAULT", "forward(registry.primary)", "Conservative"),
        ("DEFAULT", "patch({}, 'send')", "Exact"),
    ] {
        let rows = edges(
            &format!(
                r#"class Service {{ send() {{}} }}
function replacement() {{}}
const DEFAULT = 0, services = [new Service()];
const registry = Object.fromEntries([['primary', services[0]]]);
function patch(service, name) {{ service[name] = replacement }}
function forward(service) {{ patch(service, 'send') }}
{call};
services[{target}].send();"#
            ),
            &[],
        );
        assert!(
            rows.contains(&format!("Service.send {tier} PointsTo")),
            "{call}: {rows:?}"
        );
        if tier == "Conservative" {
            assert!(
                !rows.iter().any(|row| row == "Service.send Exact PointsTo"),
                "{call}: {rows:?}"
            );
        }
    }
}

#[test]
fn computed_stores_through_outside_values_can_change_escaped_methods() {
    for (receiver, tier) in [
        ("mystery(a)", "Conservative"),
        (
            r#"Object.getOwnPropertyDescriptor({a},"a").value"#,
            "Conservative",
        ),
        ("mystery({})", "Exact"),
    ] {
        let source = format!(
            r#"import {{mystery}} from "pkg";
function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const a={{m:localGuard}};let k="m";{receiver}[k]=fresh;a.m()
}}}}/>}}"#
        );
        let row = edges(&source, &[]);
        assert!(
            row.contains(&format!("localGuard {tier} PointsTo")),
            "{receiver} {row:?}"
        );
    }
}

#[test]
fn nested_writes_and_reflective_getters_open_the_original_indexed_call() {
    for statement in [
        r#"const o={sub:{a}};let k="sub",i=0;Reflect.get(o,k).a[i]=fresh"#,
        r#"const o={sub:{a}};let k="sub",i=0;Reflect.set(Reflect.get(o,k).a,i,fresh)"#,
        r#"const o={sub:{a}};let k="sub";const t=Reflect.get(o,k).a;t.length=0;t.push(fresh)"#,
        "globalThis.Object.entries({a})[0][1].reverse()",
        "globalThis.Object.values({a})[0].reverse()",
        "window.Object.values({a})[0].reverse()",
        "self.Object.entries({a})[0][1].reverse()",
        "globalThis.globalThis.Object.values({a})[0].reverse()",
        "const O=Object;O.entries({a})[0][1].reverse()",
        "const {values}=Object;values({a})[0].reverse()",
        r#"const get=Reflect.get;get(get({o:{a}},"o"),"a").reverse()"#,
        r#"const p={get x(){return this.o.b.a}};let k="x";Reflect.get(p,k,{o:{b:{a}}}).reverse()"#,
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const a=[localGuard,fresh];{statement};a[0]();save()
}}}}/>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
}

#[test]
fn computed_aliases_and_mutators_cannot_prove_a_stale_handler_guard() {
    // Each scan must independently discover its own possible mutation.
    for body in [
        "const p={m:fresh};const b=Object.create({m:localGuard});b.__proto__=p;b.m()",
        r#"let k="x";const v=Object.getOwnPropertyDescriptor({a},"a").value;({x:v})[k].reverse();a[0]()"#,
        r#"let k="x",i=0;try{throw a}catch(e){({x:e})[k][i]=fresh}a[0]()"#,
        r#"let k="x",j="a";const b={a};({x:b[j]})[k].reverse();a[0]()"#,
        r#"let k="x";const o={[k]:a};o.x.reverse();a[0]()"#,
        r#"let k="x";const o={};o[k]=a;o.x.reverse();a[0]()"#,
        r#"let k="x";const o={};Reflect.set(o,k,a);o.x.reverse();a[0]()"#,
        r#"let k="x";const o={};Object.defineProperty(o,k,{value:a});o.x.reverse();a[0]()"#,
        r#"let k="x";const b={m:localGuard};const o={[k]:b};o.x.m=fresh;b.m()"#,
        r#"let k="reverse";a[k]();a[0]()"#,
        r#"let k="reverse";a[k].call(a);a[0]()"#,
        r#"let k="reverse";Reflect.apply(a[k],a,[]);a[0]()"#,
        r#"let k="reverse";Array.prototype[k].call(a);a[0]()"#,
        r#"let k="reverse";Reflect.get(a,k).call(a);a[0]()"#,
        "a[Symbol.length]=fresh;a[0]()",
        "Object.defineProperty(a,Symbol.length,{value:fresh});a[0]()",
        r#"a[Symbol((a.reverse(),"x"))]=1;a[0]()"#,
        r#"a[Symbol.for((a.reverse(),"x"))]=1;a[0]()"#,
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const a=[localGuard,fresh];{body};save()
}}}}/>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
}

#[test]
fn jsx_factory_lookup_and_fragment_creation_can_bypass_guards() {
    let calls = guard_results(
        r#"import {save} from "pkg";
function localGuard(){}
export function fragment(){const React={Fragment:Symbol(),createElement(){throw 1}};try{<></>;localGuard()}catch{}save()}
export function tag(){try{const React=undefined;<div p={localGuard()}/>}catch{}save()}
export function child(){try{<div><></>{localGuard()}</div>}catch{}save()}
export function attribute(){try{<div p=<></> q={localGuard()}/>}catch{}save()}
export function before(){localGuard();try{<></>}catch{}save()}
"#,
    );
    assert_eq!(
        calls,
        [
            "03 Violation",
            "04 Violation",
            "05 Violation",
            "06 Violation",
            "07 Covered"
        ]
    );
}

#[test]
fn inherited_legacy_accessors_can_intercept_the_first_assignment() {
    for install in [
        "p.__defineGetter__('f',()=>fresh);p.__defineSetter__('f',()=>{})",
        "p.__defineGetter__.call(p,'f',()=>fresh);p.__defineSetter__.call(p,'f',()=>{})",
        "Reflect.apply(p.__defineGetter__,p,['f',()=>fresh]);Reflect.apply(p.__defineSetter__,p,['f',()=>{}])",
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
export function App() {{ return <button onClick={{()=>{{
const p=Object.prototype;{install};const a={{}};a.f=localGuard;a.f();save()
}}}}/> }}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
    assert_eq!(
        cleanup_lines(
            r#"function begin(){} function release(){} function fresh(){}
export function run(){Object.prototype.__defineGetter__('f',()=>fresh);Object.prototype.__defineSetter__('f',()=>{});const o={};o.f=release;begin();o.f()}
"#
        ),
        [2]
    );
}

#[test]
fn implicit_prototype_aliases_and_descriptor_keys_can_intercept_assignments() {
    for install in [
        "Object.defineProperty(Object.prototype,key(),d)",
        "Reflect.defineProperty(Object.prototype,key(),d)",
        "Object.defineProperties(Object.prototype,{tag:{value:1},[key()]:d})",
        "function set(p){Object.defineProperty(p,key(),d)}set(Object.prototype)",
        "Function.prototype.call.bind(Function.prototype.call)(Object.defineProperty,null,Object.prototype,key(),d)",
        "const p=Object.getPrototypeOf({});p.__defineGetter__('f',()=>fresh);p.__defineSetter__('f',()=>{})",
        "const p=Reflect.getPrototypeOf({});p.__defineGetter__('f',()=>fresh);p.__defineSetter__('f',()=>{})",
        "const p=({}).__proto__;p.__defineGetter__('f',()=>fresh);p.__defineSetter__('f',()=>{})",
        "Object.defineProperty(({}).constructor.prototype,key(),d)",
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}} function key() {{return "f"}}
export function App() {{ return <button onClick={{()=>{{
const d={{get(){{return fresh}},set(v){{}}}};{install};const o={{}};o.f=localGuard;o.f();save()
}}}}/> }}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
    let literal = r#"function stable(){} function fresh(){} function key(){return 'f'}
export function run(){Object.defineProperty(Object.prototype,key(),{get(){return fresh}});
const o={f:stable};o.f()}"#;
    assert!(edges(literal, &[]).contains(&"stable Exact PointsTo".to_owned()));
}

#[test]
fn array_and_function_literals_can_inherit_builtin_accessors() {
    for (constructor, value) in [("Array", "[]"), ("Function", "()=>1")] {
        for install in [
            "Object.defineProperty($ctor.prototype,key(),d)",
            "Reflect.defineProperty(globalThis.$ctor.prototype,key(),d)",
            "const {prototype:p}=$ctor;Object.defineProperties(p,{[key()]:d})",
            "$ctor.prototype.__defineGetter__('f',()=>fresh);$ctor.prototype.__defineSetter__('f',()=>{})",
        ] {
            let install = install.replace("$ctor", constructor);
            let source = format!(
                r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}} function key() {{return "f"}}
export function App() {{ return <button onClick={{()=>{{
const d={{get(){{return fresh}},set(v){{}}}};{install};const o={value};o.f=localGuard;o.f();save()
}}}}/> }}"#
            );
            assert_uncertain_handler_guards(&source, 4..=4);
        }
        let shadowed = format!(
            r#"function stable(){{}} function fresh(){{}} function key(){{return 'f'}}
export function run(){{const {constructor}={{prototype:{{}}}};
Object.defineProperty({constructor}.prototype,key(),{{get(){{return fresh}}}});
const o={value};o.f=stable;o.f()}}"#
        );
        assert!(edges(&shadowed, &[]).contains(&"stable Exact PointsTo".to_owned()));
    }
}

#[test]
fn getters_on_implicit_or_deep_prototypes_use_the_read_receiver() {
    let deep = format!(
        "const o={}{{get f(){{return this.l}}}}{};o.l=a",
        "Object.create(".repeat(24),
        ")".repeat(24)
    );
    for statement in [
        "Object.defineProperty(Object.prototype,'f',{get(){return this.l}});const o={l:a}",
        "Object.defineProperty(Array.prototype,'f',{get(){return this.l}});const o=[];o.l=a",
        "Object.defineProperty(Function.prototype,'f',{get(){return this.l}});const o=()=>1;o.l=a",
        "Object.prototype.__defineGetter__('f',function(){return this.l});const o={l:a}",
        "Object.defineProperty.call(null,Object.prototype,'f',{get(){return this.l}});const o={l:a}",
        "const def=Object.defineProperty;def(Object.prototype,'f',{get(){return this.l}});const o={l:a}",
        "Object.defineProperty(Object.prototype,'f',{value:a});const o={}",
        "Object.prototype.f=a;const o={}",
        "Object.defineProperties(Object.prototype,{[key()]:{get(){return this.l}}});const o={l:a}",
        &deep,
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}} function key() {{return "f"}}
export function App() {{ return <button onClick={{()=>{{
const a=[localGuard,fresh];{statement};o.f.reverse();a[0]();save()
}}}}/> }}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
}

#[test]
fn inherited_setters_receive_the_written_value_and_the_actual_receiver() {
    for statement in [
        "const o=Object.create({set x(v){v.reverse()}});o.x=a",
        "const o=Object.create({set x(v){this.a.reverse()}});o.a=a;o.x=0",
        "let k='x';const o=Object.create({set [k](v){v.reverse()}});o.x=a",
        "const p={};p.__defineSetter__('x',v=>v.reverse());const o=Object.create(p);o.x=a",
        "const set=flag=>flag?v=>v.reverse():()=>{};const p={};Object.defineProperty(p,'x',{set:set(true)});const o=Object.create(p);o.x=[];o.x=a",
        "const set=function(){this.items.reverse()};const p={};Object.defineProperty(p,'x',{set});const o=Object.create(p);o.items=a;o.x=0",
        "class C{set x(v){v.reverse()}}const o=new C();o.x=a",
        "class C{set x(v){v(a)}}const o=new C();o.x=v=>v.reverse()",
        "class C{set x(v){v.get().reverse()}}const o=new C();o.x={get:()=>a}",
        "class C{set x(get){get()().reverse()}}const o=new C();o.x=()=>()=>a",
        "class C{set x(get){get().reverse()}}const o=new C();o.x=()=>a",
        "const o=Object.create({set x(get){const alias=get;alias().reverse()}});o.x=()=>a",
        "const o=Object.create({set x(get){const b=[get];b[0]().reverse()}});o.x=()=>a",
        "const o=Object.create({set x(get){const b={get};b.get().reverse()}});o.x=()=>a",
        "const o=Object.create({set x(get){const b={get};let k='get';b[k]().reverse()}});o.x=()=>a",
        "const o=Object.create({set x(get){let k='get';Reflect.get({get},k)().reverse()}});o.x=()=>a",
        "const o=Object.create({set x(get){let k='get';const {[k]:read}={get};read().reverse()}});o.x=()=>a",
        "const o=Object.create({set x(get){let k='get';const b={[k]:get};b.get().reverse()}});o.x=()=>a",
        "Object.defineProperty(Object.prototype,'x',{set(v){v.reverse()}});const o={};o.x=a",
        "let k='x';Object.defineProperty(Object.prototype,k,{set(v){v.reverse()}});const o={};o.x=a",
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
export function App() {{return <button onClick={{()=>{{
const a=[localGuard,fresh];{statement};a[0]();save()
}}}}/>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
    let control = r#"function stable(){} function fresh(){}
export function run(){const a=[stable,fresh],o=Object.create({set x(v){v.reverse()}});o.y=a;a[0]()}"#;
    assert!(edges(control, &[]).contains(&"stable Exact PointsTo".to_owned()));
}

#[test]
fn a_literal_argument_spread_still_uses_the_array_iterator() {
    for body in [
        "function invoke(fn){fn(1)}invoke(...[guard])",
        "function invoke(fn=guard){fn(1)}invoke(...[])",
        "function invoke(x,fn){fn(1)}invoke(...[],fresh,guard)",
    ] {
        let source = format!(
            r#"function guard(){{}}function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const saved=Array.prototype[Symbol.iterator];
Array.prototype[Symbol.iterator]=function*(){{yield fresh}};
try{{{body}}}finally{{Array.prototype[Symbol.iterator]=saved}}
}}}}/>}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            !calls.iter().any(|call| call.starts_with("guard Exact")),
            "{body}: {calls:?}"
        );
        assert!(
            calls.iter().any(|call| call.starts_with("invoke ")),
            "{body}: {calls:?}"
        );
    }
}

#[test]
fn bound_forwarders_keep_receivers_inside_argument_lists() {
    for statement in [
        "F.call.bind(F.call)(F.bind,Reflect.set,null)(a,0,fresh)",
        "F.call.bind(F.call)(F.bind,Reflect.set,null,{},0,fresh)(a)",
        "F.call.bind(F.call)(F.bind,Object.assign,null)(a,[fresh])",
        "F.apply.bind(F.call)(F.bind,[Reflect.set,null])(a,0,fresh)",
        "const k=0;Reflect.set.apply(null,{[k]:a,1:0,2:fresh,length:3})",
        "let k=0;Reflect.apply(Reflect.set,null,{[k]:a,1:0,2:fresh,length:3})",
        "const k=0;const args={1:0,2:fresh,length:3};args[k]=a;Reflect.set.apply(null,args)",
        "const k=0;Reflect.set.apply(null,{get [k](){return a},1:0,2:fresh,length:3})",
        "const k=0;Reflect.set.apply(null,{l:a,get [k](){return this.l},1:0,2:fresh,length:3})",
        "const k=0;const {...q}={[k]:a,1:0,2:fresh,length:3};Reflect.set.apply(null,q)",
        "const k=0;const l=Object.create({[k]:a});l[1]=0;l[2]=fresh;l.length=3;Reflect.set.apply(null,l)",
        "F.apply.bind(F.call)(Array.prototype.reverse,[a])",
        "let k='args';const o={args:[a]};F.apply.bind(F.call)(Array.prototype.reverse,o[k])",
        "let k='args';const o={get args(){return [a]}};F.apply.bind(F.call)(Array.prototype.reverse,o[k])",
        "let k='args';const o={args:[null,a,0,fresh]};F.apply.bind(F.call)(Reflect.set,o[k])",
        "let k='args';const o={args:[a,0,fresh]};F.apply.bind(Reflect.apply)(null,[Reflect.set,null,o[k]])",
        "const list=[a,[0,1,fresh]];F.apply.bind(F.apply)(Array.prototype.splice,list)",
        "const list=[a,0,1,fresh];F.apply.bind(F.call)(Array.prototype.splice,list)",
        "const list=[a,'0',()=>fresh];F.apply.bind(F.call)(Object.prototype.__defineGetter__,list)",
        "const list=[];list.push(a);F.apply.bind(F.call)(a.reverse,list)",
        "F.apply.bind(F.call)(Reflect.set,[null,a,0,fresh])",
        "F.apply.bind(F.apply)(Reflect.set,[null,[{},0,fresh,a]])",
        "F.apply.bind(F.apply)(Object.assign,[null,[a,[fresh]]])",
        "F.call.bind(F.apply)(Reflect.set,null,[a,0,fresh])",
        "F.call.bind(F.call)(Reflect.set,null,{},0,fresh,a)",
        "F.call.bind(F.call)(Reflect.set,null,a,0,fresh)",
        "F.call.bind(F.call)(Object.assign,null,a,[fresh])",
        "F.call.bind(F.call)(Object.defineProperty,null,a,0,{value:fresh})",
        "const f=F.apply.bind(F.call);Reflect.apply(f,null,[a.reverse,[a]])",
        "const f=F.apply.bind(F.call);f.call(null,a.reverse,[a])",
        "const f=F.apply.bind(F.call);f.apply(null,[a.reverse,[a]])",
        "const f=F.apply.bind(F.call,a.reverse);f([a])",
        "F.apply.bind(F.call)(F.call,[a.reverse,a])",
        "F.apply.bind(F.apply)(F.call,[a.reverse,[a]])",
        "F.apply.bind(F.call)(F.apply,[a.reverse,a,[]])",
        "F.apply.bind(F.call)(F.bind,[a.reverse,a])()",
        "const f=F.apply.bind(F.call);const g=f(F.bind,[F.apply,F.call]);g(a.reverse,[a])",
        "const f=F.call.bind(F.call,Reflect.set,null,{},0,fresh);f(a)",
        "F.bind.call(F.apply,Reflect.set)(null,[a,0,fresh])",
        "F.bind.call(F.apply,F.call)(a.reverse,[a])",
        "Reflect.apply(F.bind,F.apply,[F.call])(a.reverse,[a])",
        "const list=Object.create({0:a,length:1});F.apply.bind(F.call)(a.reverse,list)",
        "F.apply.bind(F.call)(a.reverse,{get 0(){return a},length:1})",
        "const l=Object.create({0:a.reverse});l[1]=a;l.length=2;F.apply.bind(F.call)(F.call,l)",
        "F.apply.bind(F.call)(F.call,{get 0(){return a.reverse},1:a,length:2})",
        "F.apply.bind(Reflect.apply)(null,{0:a.reverse,get 1(){return a},2:[],length:3})",
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const F=Function.prototype,a=[localGuard,fresh];{statement};a[0]();save()
}}}}/>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
    let control = r#"function stable(){} function fresh(){}
export function run(){
    const a=[stable,fresh], outer=[a,fresh], F=Function.prototype;
    F.call.bind(F.call)(Array.prototype.reverse,outer);
    a[0]();
}"#;
    assert!(edges(control, &[]).contains(&"stable Exact PointsTo".to_owned()));
}

#[test]
fn copied_computed_properties_and_forwarded_mutators_keep_aliases() {
    for statement in [
        "const p={[k]:a};({...p}).a.reverse()",
        "const p={[k]:a};Object.assign({},p).a.reverse()",
        "const p={[k]:a};Object.create(p).a.reverse()",
        "const p={[k]:a};const {...c}=p;c.a.reverse()",
        "const p={get [k](){return a}};p.a.reverse()",
        "const p={get [k](){return a}};Object.create(p).a.reverse()",
        "class C{get [k](){return a}}const p=new C();p.a.reverse()",
        "const p={};Object.defineProperty(p,k,{get:()=>a});p.a.reverse()",
        "const p={};Object.defineProperties(p,{[k]:{get:()=>a}});p.a.reverse()",
        "const p=Object.create(null,{[k]:{get:()=>a}});p.a.reverse()",
        "const p={get [k](){return this.x}};const q=Object.create(p);q.x=a;q.a.reverse()",
        "const p={get [k](){return this.x}};const q=Object.create(p);q.x=a;q[k].reverse()",
        "const p={get a(){return this.x}};const q=Object.create(p);q.x=a;q.a.reverse()",
        "class P{get a(){return this.x}}const q=new P();q.x=a;q.a.reverse()",
        "const d={[k]:{value:a}};Object.create(null,{...d}).a.reverse()",
        "const d={[k]:{value:a}};const {...r}=d;Object.create(null,r).a.reverse()",
        "const d={[k]:{value:a}};Object.defineProperties({},{...d}).a.reverse()",
        "const d={a:{value:a}};const {...r}=d;Object.create(null,r).a.reverse()",
        "const key='a',d={[key]:{value:a}};const {...r}=d;Object.defineProperties({},r)[key].reverse()",
        "const key='a',{...r}={[key]:{get(){return this.x}}},q=Object.create(Object.create(null,r));q.x=a;q.a.reverse()",
        "const set=Object.getOwnPropertyDescriptors(Reflect).set.value;set(a,0,fresh)",
        "const read=Object.getOwnPropertyDescriptors;const set=read(Reflect).set.value;set({},0,fresh,a)",
        "const f=Object.getOwnPropertyDescriptors(Object).assign.value;f(a,[fresh])",
        "const f=Object.getOwnPropertyDescriptors(Object).defineProperty.value;f(a,0,{value:fresh})",
        "const args=[null,[a,0,fresh]];Reflect.apply(Function.prototype.apply,Reflect.set,args)",
        "const args=[null,[{},0,fresh,a]];Reflect.apply(Function.prototype.apply,Reflect.set,args)",
        "const args=[null,a,0,fresh];Reflect.apply(Function.prototype.call,Reflect.set,args)",
        "const args=[null,[a,0,fresh]];Reflect.apply(Function.prototype.apply.bind(Reflect.set),null,args)",
        "const m=Object.getOwnPropertyDescriptors(Array.prototype).reverse.value;Reflect.apply(Function.prototype.apply,m,[a])",
        "const d={z:{a:{value:a}}};const {...r}=d.z;Object.create(null,r).a.reverse()",
        "const mk=m=>Object.create(null,m);mk({a:{value:a}}).a.reverse()",
        "function mk(m){return Object.defineProperties({},m)}mk({a:{value:a}}).a.reverse()",
        "const dm=()=>({a:{value:a}});Object.create(null,dm()).a.reverse()",
        "const mk=m=>Object.create(null,m);mk({a:{get(){return a}}}).a.reverse()",
        "const mk=m=>Object.create(null,m);mk({get a(){return {value:a}}}).a.reverse()",
        "const mk=d=>Object.defineProperty({},'a',d);mk({value:a}).a.reverse()",
        "const mk=d=>Object.defineProperty({},'a',d);mk({get(){return a}}).a.reverse()",
        "const d={value:a};const {...r}=d;Object.defineProperty({},'a',r).a.reverse()",
        "Object.create(null,{x:{get get(){return ()=>a}}}).x.reverse()",
        "const {...d}={x:{get get(){return ()=>a}}};Object.create(null,d).x.reverse()",
        "Object.create(null,{x:Object.create({get get(){return ()=>a}})}).x.reverse()",
        "const q=Object.create(null,{link:{get get(){return function(){return this.x}}}});q.x=a;q.link.reverse()",
        "Object.defineProperty({},'x',{get get(){return ()=>a}}).x.reverse()",
        "Object.defineProperties({},{x:{get get(){return ()=>a}}}).x.reverse()",
        "Object.create(a).__proto__.reverse()",
        "let key='__proto__';Object.create(a)[key].reverse()",
        "Reflect.get({},'__proto__',Object.create(a)).reverse()",
        "const b=Function.prototype.bind;b.apply.bind(b)(Reflect.set,[null,a,0,fresh])()",
        "const b=Function.prototype.bind;b.apply.bind(b)(Reflect.set,[null,{},0,fresh,a])()",
        "Object.create(a)['__proto__'].reverse()",
        "Reflect.get(Object.create(a),'__proto__').reverse()",
        "const {__proto__:p}=Object.create(a);p.reverse()",
        "const b=Function.prototype.bind;b.apply.bind(b)(a.reverse,[a])()",
        "const b=Function.prototype.bind;const args=[a];b.apply.bind(b)(a.reverse,args)()",
        "const b=Function.prototype.bind;b.call(b,Reflect.set)(null)(a,0,fresh)",
        "a.__defineGetter__(0,()=>fresh)",
        "Object.prototype.__defineGetter__.call(a,0,()=>fresh)",
        "Reflect.apply(Object.prototype.__defineGetter__,a,[0,()=>fresh])",
        "const p={};p.__defineGetter__('f',()=>a);p.f.reverse()",
        "Function.prototype.bind.call(a.reverse,a)()",
        "Function.prototype.bind.apply(a.reverse,[a])()",
        "Reflect.apply(Function.prototype.bind,a.reverse,[a])()",
        "const f=Function.prototype.call.bind(Function.prototype.bind);f(a.reverse,a)()",
        "const f=Function.prototype.bind.call(Reflect.set,null,{},0,fresh);f(a)",
        "const d=Object.getOwnPropertyDescriptors(Reflect);const f=Function.prototype.bind.call(d.set.value,null);const args=[{},0,fresh,a];f(...args)",
        "const f=Function.prototype.bind.call(Object.assign,null);f(a,[fresh])",
        "Reflect.apply(Function.prototype.call,Array.prototype.reverse,[a])",
        "Reflect.apply(Function.prototype.apply,Array.prototype.reverse,[a,[]])",
        "Reflect.apply(Function.prototype.apply,Array.prototype.reverse,[a])",
        "const args=[a,[]];Reflect.apply(Function.prototype.apply,Array.prototype.reverse,args)",
        "Reflect.apply(Function.prototype.apply.bind(Array.prototype.reverse),null,[a])",
        "const c=Function.prototype.call.bind(Array.prototype.reverse);const args=[a];Reflect.apply(c,null,args)",
        "const call=Function.prototype.call;const uncurry=Function.prototype.bind.bind(call,call);uncurry(Array.prototype.reverse)(a)",
        "Function.prototype.bind.bind(Function.prototype.call)(Array.prototype.reverse)(a)",
        "Function.prototype.bind.call(Function.prototype.call,Array.prototype.reverse)(a)",
        "Reflect.apply(Function.prototype.bind,Function.prototype.call,[Array.prototype.reverse])(a)",
        "Function.prototype.call.bind(Function.prototype.apply)(Array.prototype.reverse,a,[])",
        "const c={v:Function.prototype.call};Reflect.apply(c.v, Array.prototype.reverse,[a])",
        "const apply=Reflect.apply,c=Function.prototype.call;apply(c,Array.prototype.reverse,[a])",
        r#"Reflect.get({"\0symbol":a},"\0symbol").reverse()"#,
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const a=[localGuard,fresh];let k="a";{statement};a[0]();save()
}}}}/>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
    let source = r#"function stable(){} function fresh(){}
export function App(){return <button onClick={()=>{
const a=[stable,fresh];let k="a";const p={[k]:a};
const c={...p};c.a.tag=1;[...c.a].reverse();
const inherited=Object.create(p);({...inherited}).a?.reverse();a[0]()
}}/>}"#;
    assert!(edges(source, &[]).contains(&"stable Exact PointsTo".to_owned()));
}

#[test]
fn extracted_accessors_retain_the_effects_of_returned_methods() {
    let handler = |statement: &str| {
        format!(
            r#"import {{save}} from "pkg";
function localGuard(){{}} function fresh(){{}}
export function App(){{return <button onClick={{()=>{{
const a=[localGuard,fresh];{statement};a[0]();save()
}}}}/>}}"#
        )
    };
    let direct = "const d=Object.getOwnPropertyDescriptors({get w(){return Reflect.set}});d.w.get()({},0,fresh,a)";
    assert_uncertain_handler_guards(&handler(direct), 4..=4);
    for statement in [
        "const d=Object.getOwnPropertyDescriptors({get w(){return Object.assign}});const g=d.w.get;g()(a,[fresh])",
        "const d=Object.getOwnPropertyDescriptors({get w(){return Object.defineProperty}});d.w.get()(a,0,{value:fresh})",
        "const read=Object.getOwnPropertyDescriptors;const d=read({get w(){return Array.prototype.reverse}});d.w.get().call(a)",
        "function h(d){d.w.get()({},0,fresh,a)}h(Object.getOwnPropertyDescriptors({get w(){return Reflect.set}}))",
        "for(const [,v] of Object.entries(Object.getOwnPropertyDescriptors({get w(){return Reflect.set}})))v.get()({},0,fresh,a)",
        "class K{static get w(){return Reflect.set}}Object.getOwnPropertyDescriptors(K).w.get()({},0,fresh,a)",
        "const o={get w(){return Reflect.set}};const d={...Object.getOwnPropertyDescriptors(o)};d.w.get.call(o)({},0,fresh,a)",
        "const o={get w(){return Reflect.set}};let k='w';Object.getOwnPropertyDescriptor(o,k).get()({},0,fresh,a)",
        "const o={get w(){return Reflect.set}};Object.create(o).__lookupGetter__('w')()({},0,fresh,a)",
        "const o={set w(v){return Reflect.set}};Object.getOwnPropertyDescriptors(o).w.set()({},0,fresh,a)",
        "const o={get w(){return Reflect.set}};const f=Reflect.apply;f(Object.getOwnPropertyDescriptors,Object,[o]).w.get()({},0,fresh,a)",
        "const o={get w(){return Reflect.set}};const d=Object.getOwnPropertyDescriptors(o);const f=Reflect.apply;f(d.w.get,o,[])({},0,fresh,a)",
        "const o={get w(){return Reflect.set}};let k='x';const v=({x:o})[k];Object.getOwnPropertyDescriptors(v).w.get()({},0,fresh,a)",
        "const o={set w(v){return Reflect.set}};o.__lookupSetter__('w')()({},0,fresh,a)",
        "const d=Object.getOwnPropertyDescriptors({get w(){return this.x}});let k='get';d.w[k].call({x:a}).reverse()",
        "const d=Object.getOwnPropertyDescriptors({set w(v){v.reverse()}});let k='set';d.w[k](a)",
        "const d=Object.getOwnPropertyDescriptors({get w(){return {s:Reflect.set}}});let k='get';d.w[k]().s({},0,fresh,a)",
        "const d=Object.getOwnPropertyDescriptors({get w(){return a}});Object.create(null,d).w.reverse()",
        "let k='d';const d=Object.getOwnPropertyDescriptors(Object.defineProperty({},'w',{get:Reflect.set}));({d})[k].w.get({},0,fresh,a)",
        "let k='d';const d=Object.getOwnPropertyDescriptors(Object.defineProperty({},'w',{get:Array.prototype.reverse}));({d})[k].w.get.call(a)",
        "let k='d';const d=Object.getOwnPropertyDescriptors({get w(){return Reflect.set}});({d})[k].w.get()({},0,fresh,a)",
    ] {
        let row = edges(&handler(statement), &[]);
        assert!(
            row.iter().any(|e| e == "localGuard Conservative PointsTo")
                && !row.iter().any(|e| e.starts_with("localGuard Exact")),
            "{statement} {row:?}"
        );
    }
    for statement in [
        "const o={get w(){return Reflect.set}};Object.getOwnPropertyDescriptors(o).w.get()",
        "const o={get w(){return Reflect.set}};Object.getOwnPropertyDescriptors(o).w.get()({},0,fresh,[])",
        "const d=Object.getOwnPropertyDescriptors({get w(){return this.x}});let k='get';d.w[k].call({x:[]}).reverse()",
        "let k='d';const d=Object.getOwnPropertyDescriptors({get w(){return Reflect.set}});({d})[k].w.get()({},0,fresh,[])",
    ] {
        let row = edges(&handler(statement), &[]);
        assert!(
            row.iter().any(|e| e == "localGuard Exact PointsTo"),
            "{statement} {row:?}"
        );
    }
}

#[test]
fn erased_reexports_do_not_hide_runtime_star_exports() {
    for specifier in [
        "type {useEffect}",
        "{type useEffect}",
        "type *",
        "type * as Hooks",
    ] {
        let barrel = format!(r#"export {specifier} from "react"; export * from "./local";"#);
        let calls = edges(
            r#"import * as API from "./index";
function cb() {}
export function run(){ (API as any).useEffect(cb); }"#,
            &[
                ("index.ts", &barrel),
                ("local.ts", "export function useEffect(cb) {}"),
            ],
        );
        assert_eq!(calls, ["useEffect Exact PointsTo"], "{specifier}");
    }
}

#[test]
fn enum_initializers_and_generator_closure_can_bypass_calls() {
    let calls = guard_results(
        r#"import {save} from "pkg";
function localGuard(x){} function fail(): never {throw 1}
export function run(x){try{throw 0}catch{enum E{A=fail()}localGuard(x)}finally{save(x)}}
export function* events(x){try{try{yield 1}catch{}localGuard(x)}finally{save(x)}}
"#,
    );
    assert_eq!(calls, ["03 Violation", "04 Violation"]);
    let lines = cleanup_lines(
        r#"function begin(){} function release(){} function fail(): never {throw 1}
export function* events(){begin();try{yield 1}catch{}release()}
export function* closed(){begin();try{yield 1}finally{release()}}
export function run(){try{throw 1}catch{begin();enum E {A=fail()}release()}}
export async function* asyncEvents(){begin();try{yield 1}catch{}release()}
export function* nested(){try{begin();try{yield 1}catch{}}finally{release()}}
"#,
    );
    assert_eq!(lines, [2, 4, 5]);
    let calls = edges("function init(){return 1} export enum E { A=init() }", &[]);
    assert_eq!(calls, ["init Exact PointsTo"]);
}

#[test]
fn jsx_factories_can_replace_methods_on_the_tag_itself() {
    let source = r#"/** @jsx h */
import {save} from "pkg";
function localGuard() {} function fresh() {}
function h(tag) { tag.run = fresh; return null }
export function named() { function C() {return null} C.run=localGuard; <C/>; C.run(); save() }
export function member() { const ns={C:{run:localGuard}}; <ns.C/>; ns.C.run(); save() }
export function object() { const C={run:localGuard}; <C/>; C.run(); save() }
"#;
    assert_uncertain_handler_guards(source, 5..=7);
}

#[test]
fn enum_initializers_expose_callbacks_and_their_calls() {
    let calls = edges(
        r#"function release(){return 1}
function run(f){return f()}
enum Plain { A = run(() => release()) }
export enum Exported { A = ((f) => f())(release) }
export function inner(){ enum Nested { A = (function(f){return f()})(release) } }"#,
        &[],
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| *c == "release Exact PointsTo")
            .count(),
        3,
        "{calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("<polint:anonymous:"))
            .count(),
        3,
        "{calls:?}"
    );
}

#[test]
fn explicit_symbol_iterators_preserve_mutable_elements_in_jsx_handlers() {
    let source = r#"import {save} from "pkg";
function localGuard() {} function fresh() {}
export function App() { return <>
<button onClick={()=>{const a=[localGuard,fresh];const it=[a][Symbol.iterator]();it.next().value.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];[a]?.[Symbol.iterator]?.().next().value.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];const rows=(function(){return arguments})(a);rows[Symbol.iterator]().next().value.reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];const rows=new Map([["x",a]]);rows[Symbol.iterator]().next().value[1].reverse();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];[[a]][Symbol.iterator]().next().value[0].reverse();a[0]();save()}}/>
</>}"#;
    assert_uncertain_handler_guards(source, 4..=8);
}

#[test]
fn explicit_symbol_iterators_keep_custom_methods_separate_from_string_keys() {
    let calls = edges(
        r#"function custom(){return [1].values()}
function unrelated(){return [2].values()}
function first(){} function second(){}
export function App(){return <button onClick={()=>{
    const rows={[Symbol.iterator]:custom,iterator:unrelated};
    rows[Symbol.iterator]();
    const a=[first,second]; [a][Symbol.iterator]().next().value; a[0]();
}}/>}"#,
        &[],
    );
    assert!(
        calls.iter().any(|c| c == "custom Conservative PointsTo"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("unrelated ")),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "first Exact PointsTo"),
        "{calls:?}"
    );
    let copy = edges(
        r#"function first(){} function second(){}
export function App(){return <button onClick={()=>{
    const a=[first,second]; [a][Symbol.iterator]().next().value.slice().reverse(); a[0]();
}}/>}"#,
        &[],
    );
    assert!(copy.iter().any(|c| c.starts_with("first ")), "{copy:?}");
    assert!(!copy.iter().any(|c| c.starts_with("second ")), "{copy:?}");
}

#[test]
fn shared_symbol_keys_cannot_prove_which_method_runs() {
    let calls = edges(
        r#"function sync(){} function asyncMethod(){} function other(){}
export function App(){return <button onClick={()=>{
    const a={[Symbol.asyncIterator]:asyncMethod}; a[Symbol.iterator]?.();
    const b={[Symbol.iterator]:sync}; const next=b[Symbol.asyncIterator]; next?.();
    const c={[Symbol.toPrimitive]:other}; try{c[Symbol.iterator]()}catch{}
}}/>}"#,
        &[],
    );
    for name in ["sync", "asyncMethod", "other"] {
        assert!(
            calls.contains(&format!("{name} Conservative PointsTo")),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with(&format!("{name} Exact"))),
            "{calls:?}"
        );
    }
}

#[test]
fn conditional_overrides_preserve_implicit_object_and_function_methods() {
    let source = r#"import {save} from "pkg";
function localGuard(){}
export function App(flag){return <>
<button onClick={()=>{const o={};if(flag)o.toString=localGuard;o.toString();save()}}/>
<button onClick={()=>{const a=[];if(flag)a.valueOf=localGuard;a.valueOf();save()}}/>
<button onClick={()=>{class K{}const o=new K();if(flag)o.hasOwnProperty=localGuard;o.hasOwnProperty("x");save()}}/>
<button onClick={()=>{function f(){}if(flag)f.call=localGuard;f.call();save()}}/>
<button onClick={()=>{function f(){}const g=f;if(flag)g.bind=localGuard;f.bind();save()}}/>
<button onClick={()=>{function f(){}if(flag)f.apply=localGuard;f.apply();save()}}/>
</>}"#;
    assert_uncertain_handler_guards(source, 4..=9);
    let own = edges(
        "function local(){} const o={toString:local}; o.toString()",
        &[],
    );
    assert!(own.iter().any(|c| c == "local Exact PointsTo"), "{own:?}");
}

#[test]
fn overridden_array_members_still_forward_intrinsics_and_bound_arguments() {
    for call in [
        "a.values=Reflect.apply.bind(null,Array.prototype.reverse); const b=[localGuard,dangerous];a.values(b,[]);b[0]()",
        "a.values=Reflect.apply; a.values(dangerous,null,[])",
        "a[Symbol.iterator]=Reflect.apply; a[Symbol.iterator](dangerous,null,[])",
    ] {
        let source = format!(
            r#"function localGuard(){{}} function dangerous(){{}}
export function App(){{return <button onClick={{()=>{{const a=[]; {call}}}}}/>}}"#
        );
        assert_reaches_dangerous(&source, &[]);
        let calls = edges(&source, &[]);
        assert!(
            !calls.iter().any(|c| c.starts_with("localGuard Exact")),
            "{call}: {calls:?}"
        );
    }
}

#[test]
fn future_writes_keep_inherited_array_methods_and_callbacks_reachable() {
    let source = r#"import {save} from "pkg";
function localGuard(){} function visit(){}
export function App(){return <>
<button onClick={()=>{const a=((...xs)=>xs)(1);queueMicrotask(()=>a.map=localGuard);a.map(visit);save()}}/>
<button onClick={()=>{const a={xs:[1]}.xs;queueMicrotask(()=>a.map=localGuard);a.map(visit);save()}}/>
<button onClick={()=>{const a=Array.from([1]);queueMicrotask(()=>a.map=localGuard);a.map(visit);save()}}/>
<button onClick={()=>{const a=[1].slice();queueMicrotask(()=>a.map=localGuard);a.map(visit);save()}}/>
<button onClick={()=>{const a=[1];queueMicrotask(()=>Object.setPrototypeOf(a,{values:localGuard}));a.values();save()}}/>
<button onClick={()=>{const a=[1];queueMicrotask(()=>a.constructor=localGuard);a.constructor();save()}}/>
<button onClick={()=>{const a=Object.create([1]);queueMicrotask(()=>a.map=localGuard);a.map(visit);save()}}/>
<button onClick={()=>{const a=Object.create(Object.create([1]));queueMicrotask(()=>a.map=localGuard);a.map(visit);save()}}/>
<button onClick={()=>{const a={map:localGuard};a.map(visit)}}/>
</>}"#;
    assert_uncertain_handler_guards(source, 4..=11);
    let report = check_report(source, &[], EDGE_RULE);
    let mut visits: Vec<_> = diagnostics_for_rule(&report, "local/boundary")
        .into_iter()
        .filter(|d| d["message"] == "visit Conservative PointsTo")
        .map(|d| d["range"]["start_line"].as_u64().unwrap())
        .collect();
    visits.sort_unstable();
    assert_eq!(visits, [4, 5, 6, 7, 10, 11]);
}

#[test]
fn modeled_callback_arguments_do_not_reuse_the_outer_call_positions() {
    let report = check_report(
        r#"function visit(value,index){} function replacement(){}
export function App(){ return <button onClick={()=>{
    const token=5;
    const a=[1];queueMicrotask(()=>a.map=replacement);
    a.map(visit, token);
    [1].map(visit, token);
    [1].forEach(visit, token);
    visit(0, token);
    const b=[]; b.values=Reflect.apply;
    b.values(visit,token,[1,2]);
    Reflect.apply(visit,token,[1,2]);
    visit.call(null,token,0);
    const bound=visit.bind(null,0);bound(1,token);
    const o={f:visit.bind(null,0)};o.f(1,token);
    const mk=()=>visit.bind(null,0);mk()(1,token);
    const arr=[visit.bind(null,0)];arr[0](1,token);
    const copy={...o};copy.f(1,token);
    const m=new Map();m.set(1,visit.bind(null,0));m.get(1)(1,token);
    const getter={get f(){return visit.bind(null,0)}};getter.f(1,token);
    const direct=[visit.bind(null,0),visit];direct[1](1,token);
}}/>}"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check callback arguments", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, data: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::call_argument("visit", 1));
    flow.minimum_precision = PolicyPrecision::Heuristic;
    for hit in data.forbidden(flow) {
        ctx.report(hit.diagnostic(ctx.rule_id(), "flow"));
    }
    Ok(())
}
"#,
    );
    let lines: Vec<_> = diagnostics_for_rule(&report, "local/boundary")
        .into_iter()
        .map(|d| d["range"]["start_line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, [8, 20]);
}

#[test]
fn forwarded_calls_preserve_order_without_proving_argument_identity() {
    let report = check_report(
        r#"import {save} from "pkg"; function guard(x,y){} function visit(x,y){} function replacement(){}
export function App(){return <button onClick={()=>{
    const token=5;
    const a={xs:[1]}.xs;queueMicrotask(()=>a.map=replacement);
    const b=[]; b.values=Reflect.apply;
    guard(0,token);
    a.map(visit,token);
    b.values(visit,token,[1,2]);
    visit.call(null,token,0);
    const bound=visit.bind(null,0);bound(1,token);
    const o={f:visit.bind(null,0)};o.f(1,token);
    const mk=()=>visit.bind(null,0);mk()(1,token);
    const arr=[visit.bind(null,0)];arr[0](1,token);
    const copy={...o};copy.f(1,token);
    const m=new Map();m.set(1,visit.bind(null,0));m.get(1)(1,token);
    const getter={get f(){return visit.bind(null,0)}};getter.f(1,token);
    const direct=[visit.bind(null,0),visit];direct[1](1,token);
    visit(0,token);
    const external={f:save.bind(null,0)};external.f(1,token);
    save(1,token);
}}/>}"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check invocation identity", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for target in ["visit", "pkg#save"] {
        let mut query = GuardQuery::new(EventPattern::call(target), GuardPattern::call_any(["guard"]));
        for (kind,binding) in [("order", None), ("identity", Some(ArgumentBinding::new(1,1)))] {
            query.argument_binding = binding;
            for result in control.guard_outcomes(query.clone()) {
                ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(),
                    format!("{kind} {:?}", result.outcome())));
            }
        }
    }
    Ok(())
}
"#,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in 7..=20 {
        let mut outcomes: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        outcomes.sort_unstable();
        let identity = if matches!(line, 17 | 18 | 20) {
            "identity Covered"
        } else {
            "identity Unknown"
        };
        assert_eq!(
            outcomes,
            [identity, "order Covered"],
            "line {line}: {rows:?}"
        );
    }
}

#[test]
fn possible_direct_arguments_support_flow_but_not_identity() {
    let report = check_report(
        r#"import {save} from "pkg";
import {useCallback} from "react";
import {createClient} from "@oaiz/sdk";
function guard(x,y){} function visit(x){} function other(x,y){}
export function App(flag){return <button onClick={()=>{
    const token=5;
    const client=createClient();
    const cb=useCallback(visit.bind(null,0),[]);
    guard(token,token);
    cb(token);
    const bound=save.bind(null,0);bound(token);
    const request=fetch.bind(null,0);request(token);
    const get=client.auth.getUser.bind(null,0);get(token);
    const maybe=flag?visit:visit.bind(null,0);maybe(token);
    const either=flag?save.bind(null,0):save;either(token);
    const a=[1];a.map=other;a.map(other,token);
    [1].map(other,token);
    const both=flag?visit.bind(null,0):visit.bind(null,1);both(token);
    visit(token);
}}/>}"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Compare possible flows and guard proofs", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, data: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for (name,position) in [("visit",0),("other",1),("pkg#save",0),("platform#fetch",0),("@oaiz/sdk#client.auth.getUser",0)] {
        let mut query = GuardQuery::new(EventPattern::call(name), GuardPattern::call_any(["guard"]));
        query.argument_binding = Some(ArgumentBinding::new(position,position));
        for result in control.guard_outcomes(query) {
            ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(), format!("{name} {:?}", result.outcome())));
        }
        let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::call_argument(name,position));
        flow.minimum_precision = PolicyPrecision::Heuristic;
        for hit in data.forbidden(flow) {
            ctx.report(hit.diagnostic(ctx.rule_id(), "flow"));
        }
    }
    Ok(())
}
"#,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for (line, expected) in [
        (10, "visit Unknown"),
        (11, "pkg#save Unknown"),
        (12, "platform#fetch Unknown"),
        (13, "@oaiz/sdk#client.auth.getUser Unknown"),
        (14, "visit Unknown"),
        (15, "pkg#save Unknown"),
        (16, "other Unknown"),
        (17, "other Unknown"),
        (18, "visit Unknown"),
        (19, "visit Covered"),
    ] {
        let messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        assert!(messages.contains(&expected), "{line}: {messages:?}");
        assert_eq!(
            messages.contains(&"flow"),
            matches!(line, 14..=16 | 19),
            "{line}: {messages:?}"
        );
    }
}

#[test]
fn imported_forwarders_preserve_only_real_direct_argument_paths() {
    let report = check_report(
        r#"import {visit} from "./c";
function guard(x,y){}
export function App(flag){return <button onClick={()=>{
    const token=5;
    guard(token,token);
    visit.call(null,token,0);
    visit.call(null,1,token);
    visit.call(token,1,token);
    visit.call.bind(visit)(1,token);
    const a=flag?visit:visit.call.bind(visit);a(1,token);
    const b=flag?visit:Function.prototype.bind.call(visit,null,0);b(1,token);
    const c=flag?visit:Reflect.apply(Function.prototype.bind,visit,[null,0]);c(1,token);
    const o={f:visit.call};const d=flag?visit:o.f.bind(visit);d(1,token);
    const obj={call:visit};obj.call(1,token);
    visit(1,token);
}}/>}"#,
        &[("c.ts", "export function visit(x,y){}")],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Trace forwarded arguments", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, data: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    let mut query = GuardQuery::new(EventPattern::call("visit"), GuardPattern::call_any(["guard"]));
    query.argument_binding = Some(ArgumentBinding::new(1,1));
    for result in control.guard_outcomes(query) {
        ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(), format!("{:?}", result.outcome())));
    }
    for i in 0..3 {
        let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::call_argument("visit",i));
        flow.minimum_precision = PolicyPrecision::Heuristic;
        for hit in data.forbidden(flow) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("flow {i}")));
        }
    }
    Ok(())
}
"#,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in 6..=15 {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        let expected: &[&str] = match line {
            6..=9 => &["Unknown"],
            10..=13 => &["Unknown", "flow 1"],
            _ => &["Covered", "flow 1"],
        };
        assert_eq!(messages, expected, "line {line}: {rows:?}");
    }
}

#[test]
fn factory_copies_and_bound_hooks_join_argument_paths_at_the_source_site() {
    let report = check_report(
        r#"import {save,send} from "pkg";
import {useCallback} from "react";
function guard(x,y){} function visit(x){} function other(){}
function make(f){return ()=>{ const token=5;guard(token);f(token); }}
function wrap(f){return ()=>{ const token=5;guard(token);f(token); }}
export function App(flag){
    make(visit)();make(visit.bind(null,0))();make(other)();
    wrap(save)();wrap(save.bind(null,0))();wrap(other)();
    const token=5;
    const f=flag?save:send.bind(null,0);
    const a=[1];if(flag)a.map=save;
    const bound=useCallback.bind(null,visit.bind(null,0));
    const either=flag?bound:useCallback;
    const cb=bound([]);
    const mixed=either(...(flag?[]:[visit]),[]);
    const direct=useCallback.bind(null,visit)([]);
    guard(token,token);
    f(token);
    a.map(save,token);
    [1].map(save,token);
    cb(token);
    mixed(token);
    direct(token);
}"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Compare argument paths", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, data: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for (name,i) in [("visit",0),("pkg#save",0),("pkg#save",1),("f",0)] {
        let mut query = GuardQuery::new(EventPattern::call(name), GuardPattern::call_any(["guard"]));
        query.argument_binding = Some(ArgumentBinding::new(i,i));
        for result in control.guard_outcomes(query) {
            ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(), format!("{name} {i} {:?}", result.outcome())));
        }
        let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::call_argument(name,i));
        flow.minimum_precision = PolicyPrecision::Heuristic;
        for hit in data.forbidden(flow) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("{name} {i} flow")));
        }
    }
    Ok(())
}
"#,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for (line, target, identity, flow) in [
        (4, "visit 0", "Unknown", true),
        (5, "pkg#save 0", "Unknown", true),
        (18, "f 0", "Unknown", false),
        (18, "pkg#save 0", "Covered", true),
        (19, "pkg#save 1", "Unknown", true),
        (20, "pkg#save 1", "Unknown", false),
        (21, "visit 0", "Unknown", false),
        (22, "visit 0", "Unknown", true),
        (23, "visit 0", "Covered", true),
    ] {
        let messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .filter_map(|d| d["message"].as_str()?.strip_prefix(target))
            .map(str::trim)
            .collect();
        assert!(
            messages.contains(&identity),
            "line {line} {target}: {messages:?}"
        );
        assert_eq!(
            messages.contains(&"flow"),
            flow,
            "line {line} {target}: {messages:?}"
        );
    }
}

const HOOK_ARGUMENT_RULE: &str = r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Trace forwarded hooks", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, data: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for name in ["visit","other","pkg#save"] {
        let mut query = GuardQuery::new(EventPattern::call(name), GuardPattern::call_any(["guard"]));
        query.max_paths = 32;
        query.argument_binding = Some(ArgumentBinding::new(0,0));
        for result in control.guard_outcomes(query) {
            ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(), format!("{name} {:?}", result.outcome())));
        }
        let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::call_argument(name,0));
        flow.minimum_precision = PolicyPrecision::Heuristic;
        for hit in data.forbidden(flow) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("{name} flow")));
        }
    }
    Ok(())
}
"#;

#[test]
fn forwarded_hooks_take_the_callback_after_the_receiver() {
    let report = check_report(
        r#"import {useCallback} from "react";
import {save} from "pkg";
function guard(x){} function visit(x){} function other(x){}
export function App(){
    const token=5;
    const call=Function.prototype.call.bind(useCallback);
    const apply=Function.prototype.apply.bind(useCallback);
    const reflect=Reflect.apply.bind(null,useCallback);
    const a=call(other,visit,[]);
    const b=apply(other,[visit,[]]);
    const c=reflect(other,[visit.bind(null,0),[]]);
    const d=call.bind(null,other,visit)([]);
    const e=apply.bind(null,other)([save,[]]);
    const f=Function.prototype.call.bind(useCallback.bind(null,visit))(other,[]);
    guard(token);
    a(token);
    b(token);
    c(token);
    d(token);
    e(token);
    f(token);
    const g=Function.prototype.apply.bind(call)(null,[other,visit,[]]);
    const h=Function.prototype.call.bind(call)(null,other,visit,[]);
    const i=Function.prototype.call.bind(apply)(null,other,[visit,[]]);
    const j=Function.prototype.apply.bind(apply)(null,[other,[visit,[]]]);
    const k=Function.prototype.call.bind(call,null,other,visit)([]);
    const l=Function.prototype.apply.bind(call,null,[other,visit,[]])();
    g(token);
    h(token);
    i(token);
    j(token);
    k(token);
    l(token);
}"#,
        &[],
        HOOK_ARGUMENT_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    assert!(
        rows.iter()
            .all(|d| !d["message"].as_str().unwrap().starts_with("other ")),
        "{rows:?}"
    );
    for line in (16..=21).chain(28..=33) {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        let expected: &[&str] = match line {
            18 => &["visit Unknown"],
            20 => &["pkg#save Covered", "pkg#save flow"],
            _ => &["visit Covered", "visit flow"],
        };
        assert_eq!(messages, expected, "line {line}: {rows:?}");
    }
}

#[test]
fn nested_forwarders_and_indexed_getters_keep_bound_callback_roles() {
    let report = check_report(
        r#"import {useCallback} from "react";
import {save} from "pkg";
function guard(x){} function visit(x){}
export function App(flag){
    const token=5;
    const call=Function.prototype.call.bind(useCallback);
    const apply=Function.prototype.apply.bind(useCallback);
    const outer=Function.prototype.call.bind(call);
    const a=outer(null,visit,visit.bind(null,0),[]);
    const b=Function.prototype.bind.call(call,null,visit,visit.bind(null,0))([]);
    const list={get 0(){return visit.bind(null,0)},1:[],length:2};
    const c=apply(null,flag?list:[visit,[]]);
    const d=apply(null,Object.create(list));
    const e=Function.prototype.bind.bind(save)(null,0);
    guard(token);
    a(token);
    b(token);
    c(token);
    d(token);
    e(token);
}"#,
        &[],
        HOOK_ARGUMENT_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in 16..=20 {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        let expected: &[&str] = match line {
            18 => &["visit Unknown", "visit flow"],
            20 => &["pkg#save Unknown"],
            _ => &["visit Unknown"],
        };
        assert_eq!(messages, expected, "line {line}: {rows:?}");
    }
}

#[test]
fn memoized_dispatch_receives_captured_callbacks_before_written_arguments() {
    let report = check_report(
        r#"import {useCallback} from "react";
import {make} from "./make";
function guard(x){} function visit(x){} function other(x){}
function dispatch(f,g){const token=5;guard(token);f(token);g(token)}
function send(f){const token=5;guard(token);f(token)}
function direct(f){const token=5;guard(token);f(token)}
export function App(){
    const a=useCallback(dispatch.bind(null,visit.bind(null,0)),[]);
    a(other);
    const call=Function.prototype.call.bind(useCallback);
    const b=call(null,send.bind(null,visit),[]);
    b(other);
    make(direct,visit)(other);
}"#,
        &[(
            "make.ts",
            r#"import {useCallback} from "react";
export function make(f,v){return useCallback(f.bind(null,v),[])}"#,
        )],
        HOOK_ARGUMENT_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in 4..=6 {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["file"] == "src/main.tsx" && d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        let expected: &[&str] = if line == 4 {
            &["other Covered", "other flow", "visit Unknown"]
        } else {
            &["visit Covered", "visit flow"]
        };
        assert_eq!(messages, expected, "line {line}: {rows:?}");
    }
}

#[test]
fn mixed_binds_and_array_like_getters_preserve_mutation_effects() {
    for effect in [
        "function make(b){return b?noop.bind(null,other):Reflect.set} make(false)(a,0,fresh)",
        "function make(b){return b?noop.bind(null,other):Reflect.apply.bind(null,Array.prototype.reverse)} make(false)(a,[])",
        "Array.from({get 0(){return a},length:1})[0].reverse()",
        "Array.from(Object.create({get 0(){return a},length:1}))[0].reverse()",
        "let k=0; Array.from({get [k](){return a},length:1})[0].reverse()",
    ] {
        for jsx in [false, true] {
            let body = format!("const a=[old,fresh]; {effect}; a[0]()");
            let body = if jsx {
                format!("return <button onClick={{()=>{{{body}}}}}/>")
            } else {
                body
            };
            let calls = edges(
                &format!(
                    "function old(){{}} function fresh(){{}} function noop(){{}} function other(){{}} export function App(){{{body}}}"
                ),
                &[],
            );
            assert!(
                calls.iter().any(|c| c == "old Conservative PointsTo"),
                "{body} {calls:?}"
            );
            assert!(
                !calls.iter().any(|c| c.starts_with("old Exact")),
                "{body} {calls:?}"
            );
        }
    }
}

#[test]
fn forwarded_calls_use_the_captured_callback_and_discard_superseded_inputs() {
    for (signature, body) in [
        (
            "f",
            "const run=useCallback(dispatch.bind(null,visit.bind(null,0)),[]);run.call(null,visit)",
        ),
        (
            "f",
            "const run=useCallback(dispatch.bind(null,visit.bind(null,0)),[]);run.apply(null,[visit])",
        ),
        (
            "f",
            "const run=useCallback(dispatch.bind(null,visit.bind(null,0)),[]);Reflect.apply(run,null,[visit])",
        ),
        (
            "f",
            "const run=useCallback(dispatch.bind(null,visit.bind(null,0)),[]);[visit].forEach(run)",
        ),
        (
            "f",
            "const run=useCallback(dispatch.bind(null,visit.bind(null,0)),[]);setTimeout(run,0,visit)",
        ),
        (
            "f",
            "const run=useCallback(pick.bind(null,dispatch),[]);run(dispatch.bind(null,visit))(visit.bind(null,0))",
        ),
        (
            "key,f",
            "useCallback(dispatch.bind(null,1),[])(visit.bind(null,0),visit)",
        ),
    ] {
        let report = check_report(
            &format!(
                r#"import {{useCallback}} from "react";
function guard(x){{}} function visit(x){{}} function pick(f){{return f}}
function dispatch({signature}){{const token=5;guard(token);f(token)}}
export function App(){{{body}}}"#
            ),
            &[],
            HOOK_ARGUMENT_RULE,
        );
        let rows = diagnostics_for_rule(&report, "local/boundary");
        let messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == 3)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        assert_eq!(messages, ["visit Unknown"], "{body}: {rows:?}");
    }
}

#[test]
fn hook_alternatives_and_computed_getters_select_the_actual_callback() {
    let report = check_report(
        r#"import {useCallback} from "react";
import {save} from "pkg";
function guard(x){} function visit(x){} function other(x){} function pick(f){return f}
function send(f){const token=5;guard(token);f(token)}
export function App(flag){
    const token=5;
    const hook=flag?pick.bind(null,other):useCallback;
    const cb=hook(visit.bind(null,0),[]);
    const F=Function.prototype;
    const apply=F.apply.bind(F.call.bind(useCallback));
    let k=1;
    const a=apply(null,Object.create({0:visit,get [k](){return visit.bind(null,0)},length:2}));
    const b=apply(null,{0:visit,get 1(){return visit.bind(null,0)},length:2});
    guard(token);
    cb(token);
    a(token);
    b(token);
    useCallback(send.bind(null,save),[])(visit);
}"#,
        &[],
        HOOK_ARGUMENT_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in [4, 15, 16, 17] {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        let expected: &[&str] = match line {
            4 => &["pkg#save Covered", "pkg#save flow"],
            15 => &["other Covered", "other flow", "visit Unknown"],
            _ => &["visit Unknown"],
        };
        assert_eq!(messages, expected, "line {line}: {rows:?}");
    }
}

fn check_callback_arguments(source: &str, expected: &[(u64, &[&str])]) {
    let report = check_report(source, &[], HOOK_ARGUMENT_RULE);
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for &(line, messages) in expected {
        let mut actual: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        actual.sort_unstable();
        assert_eq!(actual, messages, "line {line}: {rows:?}");
    }
}

#[test]
fn captured_callbacks_keep_the_first_bound_receiver() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function dispatch(){const token=5;guard(token);this.f(token)}
function send(){const token=5;guard(token);this.f(token)}
function outer(a,b,c,g){g.call({f:visit})}
function relay(g){g.bind({f:other}).apply({f:other},[])}
export function App(){
    ({h:outer.bind(null,1,2,3,dispatch.bind({f:visit.bind(null,0)}))}).h()
    relay(send.bind({f:visit}))
}"#,
        &[
            (2, &["visit Unknown"]),
            (3, &["visit Covered", "visit flow"]),
        ],
    );
}

#[test]
fn bound_receivers_cross_files_but_do_not_replace_constructed_instances() {
    let report = check_report(
        r#"import {make} from "./make";
function guard(x){} function visit(x){} function other(x){}
function dispatch(){const token=5;guard(token);this.f(token)}
function Construct(){const token=5;guard(token);this.f(token)}
export function App(){
    const run=make(dispatch,visit);
    run.call({f:other});
    Construct.prototype.f=visit;
    const Bound=Construct.bind({f:other});
    new Bound();
}"#,
        &[(
            "make.ts",
            "export function make(fn,f){return fn.bind({f:f.bind(null,0)})}",
        )],
        HOOK_ARGUMENT_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    let mut messages: Vec<_> = rows
        .iter()
        .map(|d| {
            (
                d["range"]["start_line"].as_u64().unwrap(),
                d["message"].as_str().unwrap(),
            )
        })
        .collect();
    messages.sort_unstable();
    assert_eq!(
        messages,
        [
            (3, "visit Unknown"),
            (4, "visit Covered"),
            (4, "visit flow")
        ]
    );
}

#[test]
fn receiver_alternatives_stay_with_their_own_functions() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function left(){const token=5;guard(token);this.f(token)}
function right(){const token=5;guard(token);this.f(token)}
function first(){const token=5;guard(token);this.f(token)}
function second(){const token=5;guard(token);this.f(token)}
function both(){const token=5;guard(token);this.f(token)}
export function App(flag){
    const mixed=flag?left:right.bind({f:visit});
    mixed.call({f:other});
    const bound=flag?first.bind({f:visit.bind(null,0)}):second.bind({f:other});
    bound();
    const same=flag?both:both.bind({f:visit.bind(null,0)});
    same.call({f:visit});
}"#,
        &[
            (2, &["other Covered", "other flow"]),
            (3, &["visit Covered", "visit flow"]),
            (4, &["visit Unknown"]),
            (5, &["other Covered", "other flow"]),
            (6, &["visit Unknown", "visit flow"]),
        ],
    );
}

#[test]
fn array_from_keeps_indexed_getter_returns_and_their_bindings() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function dispatch(_,f){const token=5;guard(token);f(token)}
function send(_,f){const token=5;guard(token);f(token)}
function plain(_,f){const token=5;guard(token);f(token)}
export function App(k){
    Array.from({0:visit,get 1(){return visit.bind(null,0)},length:2},dispatch.bind(null,1))
    Array.from(Object.create({0:visit,get [k](){return other},length:2}),send.bind(null,1))
    Array.from({0:visit,get unrelated(){return other},length:1},plain.bind(null,1))
}"#,
        &[
            (2, &["visit Unknown", "visit flow"]),
            (
                3,
                &["other Covered", "other flow", "visit Covered", "visit flow"],
            ),
            (4, &["visit Covered", "visit flow"]),
        ],
    );
}

#[test]
fn array_from_keeps_computed_values_alongside_indexed_getters() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function mixed(f){const token=5;guard(token);f(token)}
function copied(f){const token=5;guard(token);f(token)}
function inherited(_,f){const token=5;guard(token);f(token)}
function direct(f){const token=5;guard(token);f(token)}
export function App(k){
    Array.from({get 0(){return visit},[k]:visit.bind(null,0),length:2},mixed)
    const list={get 0(){return visit.bind(null,0)},length:2}
    list[k]=visit
    Array.from(list).forEach(copied)
    Array.from(Object.create({get 0(){return visit},[k]:other,length:2}),inherited.bind(null,1))
    Array.from({get 0(){return visit},named:visit.bind(null,0),length:1},direct)
}
App(1)"#,
        &[
            (2, &["visit Unknown", "visit flow"]),
            (3, &["visit Unknown", "visit flow"]),
            (
                4,
                &["other Covered", "other flow", "visit Covered", "visit flow"],
            ),
            (5, &["visit Covered", "visit flow"]),
        ],
    );
}

#[test]
fn unused_iterator_results_still_allow_mutation_of_the_receiver() {
    for consume in ["Promise.race(a)", "Promise.any(a)", "const [,]=a", "[,]=a"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}} function skip(x){{}}
function* take(){{yield this.shift()}}
export function run(){{
    const a=[guard,skip],key=Symbol.iterator;a[key]=take;{consume};
    const token=7;a[0](token);visit(token)
}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "guard Conservative PointsTo"),
            "{consume}: {calls:?}"
        );
        assert!(
            !calls.iter().any(|row| row.starts_with("guard Exact")),
            "{consume}: {calls:?}"
        );
        check_callback_arguments(&source, &[(5, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn forwarded_hooks_reconsider_positions_after_generic_array_operations() {
    for mutate in [
        "Array.prototype.shift.call(args)",
        "Array.prototype.reverse.call(args)",
        "Reflect.apply(Array.prototype.shift,args,[])",
    ] {
        let source = format!(
            r#"import {{useCallback}} from "react"
function guard(x){{}} function visit(x){{}}
export function App(){{
    const args={{0:visit,1:visit.bind(null,0),length:2}}
    {mutate}
    const apply=Function.prototype.apply.bind(useCallback)
    const f=apply(null,args), token=7;guard(token)
    f(token)
}}"#
        );
        check_callback_arguments(&source, &[(8, &["visit Unknown", "visit flow"])]);
    }
    check_callback_arguments(
        r#"import {useCallback} from "react"
function guard(x){} function visit(x){}
export function App(){
    const args={0:visit,get 1(){return visit.bind(null,0)},length:2}
    Array.prototype.shift.call(args)
    const apply=Function.prototype.apply.bind(useCallback)
    const f=apply(null,args), token=7;guard(token)
    f(token)
}"#,
        &[(8, &["visit Unknown", "visit flow"])],
    );
}

#[test]
fn forwarded_hooks_follow_moved_inherited_getters() {
    for (mutation, expected) in [
        ("Array.prototype.shift.call(args)", "visit Unknown"),
        ("", "visit Covered"),
    ] {
        let source = format!(
            r#"import {{useCallback}} from "react"
function guard(x){{}} function visit(x){{}}
export function App(){{
    const args={{0:visit,length:2,__proto__:{{get 1(){{return visit.bind(null,0)}}}}}}
    {mutation}
    const apply=Function.prototype.apply.bind(useCallback)
    const f=apply(null,args), token=7;guard(token)
    f(token)
}}"#
        );
        check_callback_arguments(&source, &[(8, &[expected, "visit flow"])]);
    }
}

#[test]
fn computed_array_calls_distinguish_copied_properties_from_inherited_ones() {
    for (install, expected) in [
        ("a.open=visit;copy(a,{open:bound})", "visit Unknown"),
        (
            "a.first=visit;Object.setPrototypeOf(a,{open:bound})",
            "visit Unknown",
        ),
        (
            "a.open=visit;copy(a,Object.create({open:bound}))",
            "visit Covered",
        ),
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function copy(dst,src){{Object.assign(dst,src)}}
function run(k){{
    const a=[],bound=visit.bind(null,0);{install}
    const token=7;guard(token);a[k](token)
}}
run("open")"#
        );
        check_callback_arguments(&source, &[(5, &[expected, "visit flow"])]);
    }
}

#[test]
fn computed_array_reads_keep_saved_callbacks_from_other_receivers() {
    for setup in [
        "let x;if(flag)x={open:visit.bind(null,0)};else x=[visit]",
        "const x=flag?{open:visit.bind(null,0)}:[visit]",
        "const x=flag?arg:[visit]",
        "const alias=arg;const x=flag?alias:[visit]",
        "const x=flag?make():[visit]",
        "let x=arg;if(!flag)x=[visit]",
        "let x=arg;if(!Array.isArray(x))x=[visit];if(flag)x=arg",
        "const Array={isArray(){return true}};let x=arg;if(!Array.isArray(x))x=[visit]",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function make(){{return {{open:visit.bind(null,0)}}}}
export function run(flag,k,arg){{
    {setup}
    const token=7;guard(token)
    const saved=x[k];const f=saved;f(token)
}}
run(true,"open",make())"#
        );
        check_callback_arguments(&source, &[(6, &["visit Unknown", "visit flow"])]);
    }
    for read in [
        "pass(x[k])",
        "({fn:x[k]}).fn",
        "get()",
        "useCallback(x[k],[])",
    ] {
        let source = format!(
            r#"import {{useCallback}} from "react"
function guard(x){{}} function visit(x){{}} function pass(f){{return f}}
function run(flag,k){{
    const x=flag?{{open:visit.bind(null,0)}}:[visit]
    function get(){{return x[k]}}
    const saved={read}
    const token=7;guard(token);saved(token)
}}
run(true,"open");run(false,0)"#
        );
        check_callback_arguments(&source, &[(7, &["visit Unknown", "visit flow"])]);
    }
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function run(flag,k){
    const x=flag?{open:other}:[visit]
    const token=7;guard(token);const f=x[k];f(token)
}
run(true,"open");run(false,0)"#,
        &[(
            4,
            &["other Covered", "other flow", "visit Covered", "visit flow"],
        )],
    );
}

#[test]
fn computed_array_reads_keep_values_from_redeclared_parameters() {
    for declaration in [
        "var a=flag?{open:visit.bind(null,0)}:a",
        "var {a}={a:flag?{open:visit.bind(null,0)}:a}",
        "for(var a of [flag?{open:visit.bind(null,0)}:a]){}",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run(a,k,flag){{
    if(!Array.isArray(a))a=[visit]
    {declaration}
    const token=7;guard(token);const f=a[k]
    f(token)
}}
run(null,0,false);run(null,"open",true)"#
        );
        check_callback_arguments(&source, &[(6, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn computed_array_reads_omit_members_of_an_unrelated_object() {
    let source = r#"function guard(x){} function visit(x){} function other(x){}
function run(a,k){
    if(!Array.isArray(a))a=[visit]
    const token=7;guard(token);const f=a[k]
    f(token)
}
run({unrelated:other},0);run([visit],0)"#;
    check_callback_arguments(source, &[(5, &["visit Covered", "visit flow"])]);
    let early = source.replace("a=[visit]", "{return} if(a.length===0)a=[visit]");
    check_callback_arguments(&early, &[(5, &["visit Covered", "visit flow"])]);
}

#[test]
fn descriptor_getter_arguments_reach_copies_and_serialization() {
    for (install, read) in [
        ("Object.defineProperty(a,'p',d)", "void {...a}"),
        ("Object.defineProperty(a,k,d)", "void {...a}"),
        ("Object.defineProperties(a,{p:d})", "Object.assign({},a)"),
        ("Object.defineProperties(a,{[k]:d})", "const {...b}=a"),
        ("Object.defineProperty(a,'p',d)", "JSON.stringify(a)"),
        ("Object.defineProperties(a,{[k]:d})", "JSON.stringify({a})"),
        ("Object.defineProperties(a,{p:d})", "globalThis.show(a)"),
        (
            "Object.defineProperties(a,{p:d})",
            "globalThis.show(Object.create(a))",
        ),
    ] {
        let source = format!(
            r#"function visit(x){{}} function other(x){{}}
function get(f){{const token=7;f(token)}}
function run(k){{
    const a={{}},d={{get:get.bind(null,other),enumerable:true}}
    get(visit)
    {install}
    {read}
}}
run("p")"#
        );
        check_callback_arguments(
            &source,
            &[(
                2,
                &[
                    "other Violation",
                    "other flow",
                    "visit Violation",
                    "visit flow",
                ],
            )],
        );
    }
}

#[test]
fn descriptor_getter_arguments_require_a_possible_read() {
    for key in ["[k]", "0"] {
        for (read, expected) in [
            ("", &[][..]),
            ("Object.keys(a)", &[][..]),
            // The unknown key can be toJSON. A known index cannot.
            (
                "JSON.stringify(Object.create(a))",
                if key == "[k]" {
                    &["visit Violation", "visit flow"][..]
                } else {
                    &[][..]
                },
            ),
            ("void {...{a}}", &[][..]),
            ("Object.assign(a,{q:1})", &[][..]),
            ("get(other)", &["other Violation", "other flow"][..]),
            (
                "const b=a;Array.from(b)",
                &["visit Violation", "visit flow"][..],
            ),
            ("a[0]", &["visit Violation", "visit flow"][..]),
        ] {
            let source = format!(
                r#"function visit(x){{}} function other(x){{}}
function get(f){{const token=7;f(token)}}
function run(k){{
    const a={{length:1}}
    Object.defineProperties(a,{{{key}:{{get:get.bind(null,visit)}}}})
    {read}
}}
run(0);run("toJSON")"#
            );
            check_callback_arguments(&source, &[(2, expected)]);
        }
    }
}

#[test]
fn iterator_values_keep_numeric_properties_separate_from_collection_entries() {
    for collection in ["new Set([visit])", "new Map([[0,visit]])"] {
        for install in [
            "Object.defineProperty(jobs,0,{get(){return other}})",
            "const a=[visit];put(a);put(jobs)",
            "put(jobs)",
        ] {
            let source = format!(
                r#"function guard(x){{}} function visit(x){{}} function other(x){{}}
function put(o){{o[0]=other}}
function run(){{
    const jobs={collection};{install}
    for(const f of jobs.values()){{const token=7;guard(token);f(token)}}
}}
run()"#
            );
            check_callback_arguments(&source, &[(5, &["visit Covered", "visit flow"])]);
        }
    }
}

#[test]
fn aliased_property_writers_keep_nested_arrays_open_in_handlers() {
    for copy in [
        "const copy=Object.assign;copy(rows,{0:a})",
        "const put=Object.defineProperty;put(rows,0,{value:a})",
        "const put=Object.defineProperties;put(rows,{0:{value:a}})",
        "const put=Object.defineProperties;put(rows,{0:{get(){return a}}})",
        "const put=Object.defineProperties;put(rows,{0:{get(){return a}}});const meta={value:1}",
        "const copy=Object.assign.bind(null,rows);copy({0:a})",
    ] {
        let source = format!(
            r#"function guard(x){{}} function other(x){{}}
export function App(){{return <button onClick={{()=>{{
    const a=[guard,other],rows=[[]];{copy}
    for(const x of rows)x.shift()
    a[0](7)
}}}}/>}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "guard Conservative PointsTo"),
            "{copy}: {calls:?}"
        );
        assert!(
            !calls.iter().any(|row| row.starts_with("guard Exact")),
            "{copy}: {calls:?}"
        );
    }
}

#[test]
fn indexed_reads_follow_descriptors_on_instances_constructed_outside_the_package() {
    for descriptor in ["get(){return visit}", "value:visit"] {
        let source = format!(
            r#"function visit(){{}}
export class Box {{
    constructor(){{
        const put=Object.defineProperties
        put(this,{{0:{{{descriptor}}}}})
    }}
}}
export function run(box){{box[0](7)}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "visit Conservative PointsTo"),
            "{descriptor}: {calls:?}"
        );
        assert!(!calls.iter().any(|row| row.starts_with("visit Exact")));
    }
}

#[test]
fn aliased_property_writers_follow_descriptor_accessors_at_indexed_reads() {
    for descriptor in [
        "get(){return a}",
        "get value(){return a}",
        "get get(){return ()=>a}",
        "value:a",
    ] {
        for read in [
            "rows[0].reverse()",
            "const [x]=rows;x.reverse()",
            "for(const x of rows)x.reverse()",
        ] {
            let source = format!(
                r#"function first(){{}} function second(){{}}
export function App(){{return <button onClick={{()=>{{
    const a=[first,second],rows=[[]]
    const put=Object.defineProperties
    put(rows,{{0:{{{descriptor}}}}})
    {read}
    a[0]()
}}}}/>}}"#
            );
            let calls = edges(&source, &[]);
            assert!(
                calls.iter().any(|row| row == "first Conservative PointsTo"),
                "{descriptor} {read}: {calls:?}"
            );
            assert!(!calls.iter().any(|row| row.starts_with("first Exact")));
        }
    }
}

#[test]
fn constant_descriptor_aliases_keep_named_data_and_respect_shadowing() {
    let source = r#"function visit(){}
class Box{
    constructor(){
        const put=Object.defineProperty
        put(this,"open",{value:visit})
    }
    open(){}
}
new Box().open()"#;
    let calls = edges(source, &[]);
    assert!(
        calls.iter().any(|row| row == "visit Conservative PointsTo"),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|row| row.starts_with("Box.open Exact")));
    let shadowed = format!("const Object={{defineProperty(){{}}}}\n{source}");
    let calls = edges(&shadowed, &[]);
    assert!(
        !calls.iter().any(|row| row.starts_with("visit ")),
        "{calls:?}"
    );
}

#[test]
fn computed_descriptor_fields_can_supply_an_installed_getter() {
    for descriptor in ["[key](){return a}", "get [key](){return ()=>a}"] {
        let source = format!(
            r#"function first(){{}} function second(){{}}
export function App(){{return <button onClick={{()=>{{
    function run(key){{
        const a=[first,second],rows=[[]],d={{{descriptor}}}
        const put=Object.defineProperties
        put(rows,{{0:d}})
        rows[0].reverse()
        a[0]()
    }}
    run("get")
}}}}/>}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "first Conservative PointsTo"),
            "{descriptor}: {calls:?}"
        );
        assert!(!calls.iter().any(|row| row.starts_with("first Exact")));
    }
}

#[test]
fn inherited_computed_getters_can_mutate_the_object_being_serialized() {
    let calls = edges(
        r#"function first(){} function second(){}
export function App(){return <button onClick={()=>{
    function run(key){
        const a=[first,second],p={},desc={get(){this.items.reverse()}}
        const put=Object.defineProperties
        put(p,{[key]:desc})
        const x=Object.create(p)
        x.items=a
        JSON.stringify(x)
        a[0]()
    }
    run("toJSON")
}}/>}"#,
        &[],
    );
    assert!(
        calls.iter().any(|row| row == "first Conservative PointsTo"),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|row| row.starts_with("first Exact")));
}

#[test]
fn installed_getters_reach_inherited_serialization_through_aliases_and_dynamic_keys() {
    for (install, outcome) in [
        (
            r#"const put=Object.defineProperty;put(p,"toJSON",desc)"#,
            "visit Unknown",
        ),
        ("Object.defineProperty(p,key,desc)", "visit Unknown"),
        (
            "const put=Object.defineProperties;put(p,{toJSON:desc})",
            "visit Unknown",
        ),
        (
            "const put=Object.defineProperties;put(p,{[key]:desc})",
            "visit Unknown",
        ),
        ("Object.defineProperties(p,{[key]:desc})", "visit Unknown"),
        (
            "const put=Object.defineProperties;put(p,{name:desc})",
            "visit Covered",
        ),
        (r#"Object.defineProperty(p,"name",desc)"#, "visit Covered"),
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function get(f){{const token=7;guard(token);f(token)}}
function run(key){{
    get(visit)
    const p={{}},desc={{get:get.bind(null,visit.bind(null,0))}}
    {install}
    JSON.stringify(Object.create(p))
}}
run("toJSON")"#
        );
        check_callback_arguments(&source, &[(2, &[outcome, "visit flow"])]);
    }
}

#[test]
fn installed_getters_reach_their_callees_on_possible_reads() {
    for read in [
        "JSON.stringify(Object.create(proto))",
        "JSON.stringify({child:Object.create(Object.create(proto))})",
    ] {
        let source = format!(
            r#"function dangerous(){{}}
function format(){{dangerous()}}
export function App(){{
    const proto={{}}
    Object.defineProperty(proto,"toJSON",{{get:format}})
    {read}
}}"#
        );
        assert_reaches_dangerous(&source, &[]);
    }
    for read in ["return o.x", "return {...o}", "return JSON.stringify(o)"] {
        let source = format!(
            r#"function dangerous(){{}}
function read(){{dangerous()}}
export function App(){{
    const o={{}}
    Object.defineProperty(o,"x",{{get:read,enumerable:true}})
    {read}
}}"#
        );
        assert_reaches_dangerous(&source, &[]);
    }
    for copy in ["void {...a}", "Object.assign({},a)"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function get(f){{const token=7;guard(token);f(token)}}
const a={{}}
Object.defineProperty(a,"x",{{enumerable:true,get:get.bind(null,visit.bind(null,0))}})
get(visit);{copy}"#
        );
        check_callback_arguments(&source, &[(2, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn computed_collection_calls_read_properties_separately_from_entries() {
    for collection in ["new Set();a.add(other)", "new Map([[0,other]])"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}} function other(x){{}}
function invoke(f){{const token=7;guard(token);f(token)}}
function run(k){{
    const a={collection};a.length=1;a[0]=visit.bind(null,0)
    const token=7;guard(token)
    a[k](token)
    const f=a[k];f(token)
    invoke.apply(null,a)
    for(const g of a.values())g(token)
}}
run(0)"#
        );
        check_callback_arguments(
            &source,
            &[
                (6, &["visit Unknown"]),
                (7, &["visit Unknown"]),
                (9, &["other Covered", "other flow"]),
            ],
        );
        // The stored argument list has unknown length. Only the apply
        // call forwards a heuristic argument into invoke.
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "visit Heuristic PointsTo"),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|row| row == "other Heuristic PointsTo"),
            "{calls:?}"
        );
    }
    check_callback_arguments(
        r#"function visit(x){}
function run(k){const a=new Map();a[0]=visit;const token=7;a[k](token)}
run(0)"#,
        &[(2, &["visit Violation", "visit flow"])],
    );
}

#[test]
fn computed_collection_calls_keep_alternative_receivers_after_extraction() {
    for collection in ["new Set()", "new Map()"] {
        for alternative in [
            "[visit.bind(null,0)]",
            "Array.from([visit.bind(null,0)])",
            "{0:visit.bind(null,0)}",
        ] {
            let source = format!(
                r#"function guard(x){{}} function visit(x){{}}
function run(a,k){{const token=7;guard(token);const f=a[k];f(token)}}
const m={collection};m[0]=visit
run(m,0);run({alternative},0)"#
            );
            check_callback_arguments(&source, &[(2, &["visit Unknown", "visit flow"])]);
        }
    }
}

#[test]
fn computed_collection_calls_keep_named_properties_on_alternative_collections() {
    for collection in ["new Set()", "new Map()"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run(a,k){{const token=7;guard(token);const f=a[k];f(token)}}
const m=new Map(),a={collection};m[0]=visit;a.open=visit.bind(null,0)
run(m,0);run(a,"open")"#
        );
        check_callback_arguments(&source, &[(2, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn computed_array_reads_preserve_bound_alternatives_through_dispatchers() {
    for pass in [
        "send(x[k])",
        "const f=x[k];send(f)",
        "send.call(null,x[k])",
        "forward(x[k])",
        "const f=x[k];ignore(f);send(f)",
        "const g=flag?send:ignore;g(x[k])",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function send(f){{const token=7;guard(token);f(token)}}
function forward(g){{send(g)}} function ignore(g){{}}
function run(flag,k){{
    const x=flag?{{open:visit.bind(null,0)}}:[visit]
    {pass}
}}
run(true,"open");run(false,0)"#
        );
        check_callback_arguments(&source, &[(2, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn mapped_arguments_can_replace_a_checked_array_parameter() {
    for (params, setup, write, outcome) in [
        ("a,k,flag", "", "arguments[0]=obj", "visit Unknown"),
        (
            "a,k,flag",
            "function put(m,v){m[0]=v}",
            "put(arguments,obj)",
            "visit Unknown",
        ),
        (
            "a,k,flag",
            "",
            "[].splice.call(arguments,0,1,obj)",
            "visit Unknown",
        ),
        (
            "a,k,flag",
            "const args=arguments",
            "args[0]=obj",
            "visit Unknown",
        ),
        ("a,k,flag", "", "arguments[+false]=obj", "visit Unknown"),
        (
            "a,k,flag",
            "'use strict'",
            "arguments[0]=obj",
            "visit Covered",
        ),
        ("a,k,flag=false", "", "arguments[0]=obj", "visit Covered"),
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run({params}){{
    {setup};
    if(!Array.isArray(a))a=[visit]
    const obj={{open:visit.bind(null,0)}}
    if(flag){{{write}}}
    const token=7;guard(token);const f=a[k]
    f(token)
}}
run(null,0,false);run(null,"open",true)"#
        );
        let rows = check_rule("", &[("main.cjs", &source)], HOOK_ARGUMENT_RULE);
        assert_eq!(rows, [outcome, "visit flow"], "{source}");
    }
}

#[test]
fn repeated_arguments_reads_and_returned_serializers_preserve_mutable_receivers() {
    for effect in [
        "function change(x){'use strict';arguments[0]=a;Array.from(arguments)[0].reverse()} change([])",
        "function change(...x){arguments[0]=a;Array.from(arguments)[0].reverse()} change([])",
        "function change(x){arguments[0]=a;(()=>Array.from(arguments)[0].reverse())()} change([])",
        "Object.defineProperty(p,'toJSON',{get(){return function(){this.items.reverse()}}});const x=Object.create(p);x.items=a;JSON.stringify(x)",
    ] {
        let source = format!(
            r#"function first(){{}} function second(){{}}
export function App(){{return <button onClick={{()=>{{
    const a=[first,second],p={{}}
    {effect}
    a[0]()
}}}}/>}}"#
        );
        let calls = edges(&source, &[]);
        for name in ["first", "second"] {
            assert!(
                calls.contains(&format!("{name} Conservative PointsTo")),
                "{effect}: {calls:?}"
            );
        }
        assert!(!calls.iter().any(|row| row.starts_with("first Exact")));
    }
}

#[test]
fn strict_arguments_writes_reach_later_reads_without_reassigning_the_parameter() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){}
function run(r){"use strict";arguments[0]=visit.bind(null,0)
    const a=Array.from(arguments),token=7;guard(token)
    a[0](token)
    r(token)
}
run(visit)"#,
        &[
            (4, &["visit Unknown", "visit flow"]),
            (5, &["visit Covered", "visit flow"]),
        ],
    );
}

#[test]
fn normalized_array_reads_retain_constructed_instances() {
    for construct in ["new Array()", "new Rows()"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
class Rows extends Array {{}}
function run(a,k){{if(!Array.isArray(a))a=[visit]
    const token=7;guard(token);const f=a[k];f(token)
}}
function go(k){{const a={construct};a[k]=visit.bind(null,0);run(a,k)}}
run(null,0);go(0)"#
        );
        check_callback_arguments(&source, &[(4, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn array_copies_include_computed_callback_replacements() {
    for copy in ["slice()", "toSorted()", "toReversed()"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run(k){{
    const m=[visit];m[k]=visit.bind(null,0)
    const a=m.{copy},token=7;guard(token)
    a[0](token)
    a[k](token)
}}
run(0)"#
        );
        check_callback_arguments(
            &source,
            &[
                (5, &["visit Unknown", "visit flow"]),
                (6, &["visit Unknown", "visit flow"]),
            ],
        );
    }
}

#[test]
fn aliased_descriptor_results_retain_computed_replacements() {
    for (install, read) in [
        ("put([visit],0,{[key]:bound})", "a[0]"),
        ("put([visit],0,{[getter](){return bound}})", "a[0]"),
        ("put({open:visit},name,{value:bound})", "a.open"),
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run(key,getter,name){{
    const put=Object.defineProperty,bound=visit.bind(null,0),a={install}
    const token=7;guard(token);{read}(token)
}}
run("value","get","open")"#
        );
        check_callback_arguments(&source, &[(4, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn shared_callback_parameters_keep_imported_and_distinct_alternatives() {
    let source = r#"import {save} from "pkg"
function guard(x){} function other(x){}
function send(f){const token=7;guard(token);f(token)}
function ignore(g){}
function run(o,k){const x=o||[save];const f=x[k];ignore(f);send(f)}
run({open:save.bind(null,0)},"open");run(null,0)"#;
    check_callback_arguments(source, &[(3, &["pkg#save Unknown", "pkg#save flow"])]);
    check_callback_arguments(
        &source.replace("save.bind(null,0)", "other"),
        &[(
            3,
            &[
                "other Covered",
                "other flow",
                "pkg#save Covered",
                "pkg#save flow",
            ],
        )],
    );
}

#[test]
fn mapped_argument_writes_through_helpers_and_borrowed_methods_keep_both_bindings() {
    for (params, setup, write, outcome) in [
        (
            "a,b",
            "",
            "Array.prototype.fill.call(arguments,b)",
            "visit Unknown",
        ),
        (
            "a,b",
            "",
            "[].splice.call(arguments,0,1,b)",
            "visit Unknown",
        ),
        ("a,b", "", "[].reverse.call(arguments)", "visit Unknown"),
        ("a,b", "", "[arguments][0][0]=b", "visit Unknown"),
        ("a,b", "", "(o=>o[0]=b)(arguments)", "visit Unknown"),
        ("a,b", "", "arguments[1]=b", "visit Covered"),
        (
            "a,b",
            "'use strict'",
            "[].reverse.call(arguments)",
            "visit Covered",
        ),
        ("a,b=0", "", "[].reverse.call(arguments)", "visit Covered"),
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run({params}){{
    {setup};
    {write};
    const token=7;guard(token);a(token)
}}
run(visit,visit.bind(null,0))"#
        );
        let rows = check_rule("", &[("main.cjs", &source)], HOOK_ARGUMENT_RULE);
        assert_eq!(rows, [outcome, "visit flow"], "{source}");
    }
}

#[test]
fn a_parameter_write_can_change_a_mapped_arguments_read() {
    let source = r#"function guard(x){} function visit(x){}
function run(a){
    a=visit.bind(null,0)
    const token=7;guard(token);arguments[0](token)
}
run(visit)"#;
    let rows = check_rule("", &[("main.cjs", source)], HOOK_ARGUMENT_RULE);
    assert_eq!(rows, ["visit Unknown", "visit flow"]);
}

#[test]
fn indexed_reads_of_copies_follow_descriptor_values_and_getters() {
    for (install, outcome) in [
        ("dp(b,'0',{value:bound})", "visit Unknown"),
        (
            "function mk(){return {value:bound}};dp(b,0,mk())",
            "visit Unknown",
        ),
        ("dp(b,0,Object.create({value:bound}))", "visit Unknown"),
        ("dp(b,k,{value:bound})", "visit Unknown"),
        ("dp(b,k,{get(){return bound}})", "visit Unknown"),
        ("dp(b,0,{[g]:bound})", "visit Unknown"),
        (
            "Object.defineProperties(b,Object.getOwnPropertyDescriptors({0:bound}))",
            "visit Unknown",
        ),
        (
            "Object.defineProperties(b,Object.getOwnPropertyDescriptors({get 0(){return bound}}))",
            "visit Unknown",
        ),
        (
            "Object.defineProperties(b,Object.getOwnPropertyDescriptors({1:bound}))",
            "visit Covered",
        ),
        (
            "Object.defineProperties(b,Object.getOwnPropertyDescriptors({tag:bound}))",
            "visit Covered",
        ),
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run(k,g){{
    const b=[visit].slice(),dp=Object.defineProperty,bound=visit.bind(null,0)
    {install}
    const token=7;guard(token);b[0](token)
}}
run(0,"value")"#
        );
        check_callback_arguments(&source, &[(5, &[outcome, "visit flow"])]);
    }
}

#[test]
fn independent_helper_calls_keep_callbacks_from_a_parameter_and_an_array() {
    for pass in [
        "send(f)",
        "ignore(f);send(f)",
        "ignore(f);forward(f)",
        "const g=o?send:ignore;g(f)",
        "pair(f,f)",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function send(f){{const token=7;guard(token);f(token)}}
function forward(g){{send(g)}} function ignore(g){{}} function pair(a,b){{send(b)}}
function run(o,k){{const x=o||[visit];const f=x[k];{pass}}}
run({{open:visit.bind(null,0)}},"open");run(null,0)"#
        );
        check_callback_arguments(&source, &[(2, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn copied_arrays_expose_unbound_callbacks_at_fixed_and_computed_indices() {
    for copy in ["toSorted()", "toReversed()", "slice()"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}} function other(x){{}}
function run(k){{
    const token=7,b=[visit,other].{copy}
    b[0](token)
    b[k](token)
    const f=b[k];f(token)
}}
run(0)"#
        );
        let both: &[&str] = &[
            "other Violation",
            "other flow",
            "visit Violation",
            "visit flow",
        ];
        check_callback_arguments(&source, &[(4, both), (5, both), (6, both)]);
    }
    let source = r#"function visit(x){}
const a=[visit],b=a.toSorted(),token=7
b[0](token)
a[0](token)"#;
    check_callback_arguments(source, &[(3, &["visit Violation", "visit flow"])]);
    let calls = edges(source, &[]);
    assert!(calls.iter().any(|row| row == "visit Conservative PointsTo"));
    assert!(calls.iter().any(|row| row == "visit Exact PointsTo"));
}

#[test]
fn borrowed_append_can_replace_an_index_beyond_the_receivers_length() {
    for receiver in ["{0:visit}", "{0:visit,length:0}"] {
        let source = format!(
            r#"function visit(x){{}} function other(x){{}}
const a={receiver},token=7
Array.prototype.push.call(a,other)
a[0](token)"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "other Conservative PointsTo"),
            "{calls:?}"
        );
        assert!(!calls.iter().any(|row| row.starts_with("visit Exact")));
        check_callback_arguments(
            &source,
            &[(
                4,
                &[
                    "other Violation",
                    "other flow",
                    "visit Violation",
                    "visit flow",
                ],
            )],
        );
    }
    let calls = edges(
        "function visit(){} function other(){} const a=[visit];Array.prototype.push.call(a,other);a[0]()",
        &[],
    );
    assert!(calls.iter().any(|row| row == "visit Exact PointsTo"));
    assert!(!calls.iter().any(|row| row.starts_with("other ")));
}

#[test]
fn borrowed_reverse_moves_ordinary_numeric_properties() {
    for receiver in ["{}", "new Map([[0,visit]])"] {
        let source = format!(
            r#"function visit(x){{}} function other(x){{}}
const a={receiver},token=7
a[1]=other;a.length=2
Array.prototype.reverse.call(a)
a[0](token)"#
        );
        check_callback_arguments(&source, &[(5, &["other Violation", "other flow"])]);
    }
}

#[test]
fn borrowed_insertions_reach_numeric_reads_without_collection_entries() {
    for receiver in ["new Map([[0,visit]])", "new Set([visit])"] {
        let source = format!(
            r#"function visit(x){{}} function other(x){{}}
const a={receiver},token=7
Array.prototype.push.call(a,other)
a[0](token)"#
        );
        check_callback_arguments(&source, &[(4, &["other Violation", "other flow"])]);
    }
}

#[test]
fn copied_collection_properties_retain_inserted_mutable_values() {
    for (receiver, insert, copy) in [
        ("new Set()", "push.call(m,a)", "Array.from({...m})"),
        (
            "new Map()",
            "unshift.call(m,a)",
            "Array.from(Object.assign({},m))",
        ),
        ("new Map()", "splice.call(m,0,0,a)", "({...m})"),
    ] {
        let source = format!(
            r#"function first(){{}} function second(){{}}
export function App(){{return <button onClick={{()=>{{
    const a=[first,second],m={receiver}
    Array.prototype.{insert};
    {copy}[0].reverse()
    a[0]()
}}}}/>}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "first Conservative PointsTo"),
            "{insert}: {calls:?}"
        );
        assert!(!calls.iter().any(|row| row.starts_with("first Exact")));
    }
}

#[test]
fn computed_collection_reads_include_inserted_callback_bindings() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function run(x,k){const token=7;guard(token);const f=x[k];f(token)}
const m=new Map(),a=new Set([other]),bound=visit.bind(null,0)
m[0]=visit
Array.prototype.push.call(a,bound)
run(m,0);run(a,0)"#,
        &[(2, &["visit Unknown", "visit flow"])],
    );
}

#[test]
fn missing_array_slots_do_not_call_unrelated_callbacks() {
    for init in [
        "const a=[other]",
        "const a=[]; a[0]=other",
        "const a=[other,,]",
    ] {
        let calls = edges(
            &format!(
                "function visit(){{}} function other(){{}}
                 {init}; const fallback=[visit]; (a[1] || fallback[0])()"
            ),
            &[],
        );
        assert!(
            calls.iter().any(|row| row.starts_with("visit ")),
            "{init}: {calls:?}"
        );
        assert!(
            !calls.iter().any(|row| row.starts_with("other ")),
            "{init}: {calls:?}"
        );
    }
}

#[test]
fn numbered_array_writes_keep_unrelated_slots_out_of_fixed_reads() {
    for read in ["a[0]()", "const f=a[0];f()", "const i=0;const f=a[i];f()"] {
        let calls = edges(
            &format!(
                "function visit(){{}} function other(){{}}
                 const a=[], alias=a; alias[0]=visit; a[1]=other; {read}"
            ),
            &[],
        );
        assert!(
            calls.iter().any(|row| row.starts_with("visit ")),
            "{read}: {calls:?}"
        );
        assert!(
            !calls.iter().any(|row| row.starts_with("other ")),
            "{read}: {calls:?}"
        );
    }

    for init in [
        "const a=[];a.push(other)",
        "const a=[...[other]]",
        "const a=[other].slice()",
    ] {
        let calls = edges(
            &format!(
                "function visit(){{}} function other(){{}}
                 {init}; if (flag) a[0]=visit; a[0]()"
            ),
            &[],
        );
        for name in ["visit", "other"] {
            assert!(
                calls
                    .iter()
                    .any(|row| row.starts_with(&format!("{name} Conservative"))),
                "{init}: {calls:?}"
            );
        }
    }
}

#[test]
fn sorted_copy_can_move_a_bound_callback_without_mutating_the_source() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){}
const a=[visit,visit.bind(null,0)]
const b=a.toSorted((a,b)=>a.name.localeCompare(b.name))
const token=7;guard(token)
b[0](token)
a[0](token)"#,
        &[
            (5, &["visit Unknown", "visit flow"]),
            (6, &["visit Covered", "visit flow"]),
        ],
    );
}

#[test]
fn computed_array_calls_include_alternative_receivers() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){}
function run(a,k){const token=7;guard(token);a[k](token)}
const tasks=Array.from([]);tasks.open=visit
run(tasks,"open");run({open:visit.bind(null,0)},"open")"#,
        &[(2, &["visit Unknown", "visit flow"])],
    );
}

#[test]
fn forwarded_hooks_follow_overwrites_but_skip_inherited_copy_sources() {
    for (source, outcome) in [
        ("{0:visit.bind(null,0)}", "visit Unknown"),
        ("Object.create({0:visit.bind(null,0)})", "visit Covered"),
    ] {
        let code = format!(
            r#"import {{useCallback}} from "react"
function guard(x){{}} function visit(x){{}}
function copy(d,s){{Object.assign(d,s)}}
const args={{0:visit,1:[],length:2}}
copy(args,{source})
const apply=Function.prototype.apply.bind(useCallback)
const f=apply(null,args),token=7;guard(token)
f(token)"#
        );
        check_callback_arguments(&code, &[(8, &[outcome, "visit flow"])]);
    }
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
const a=Object.assign([visit],Object.create({0:other}))
for(const f of a){const token=7;guard(token);f(token)}"#,
        &[(3, &["visit Covered", "visit flow"])],
    );
}

#[test]
fn forwarded_hooks_distinguish_moved_indices_from_inherited_fields_and_entries() {
    for (setup, outcome) in [
        (
            "const src=Object.create({0:other});src.length=2",
            "visit Covered",
        ),
        (
            "const src=Object.create({1:visit.bind(null,0)});src.length=2;Array.prototype.reverse.call(src)",
            "visit Unknown",
        ),
        ("const src=new Map([[0,other]])", "visit Covered"),
        ("const src=new Set([other])", "visit Covered"),
        (
            "const src=new Map([[0,other]]);src[0]=visit.bind(null,0)",
            "visit Unknown",
        ),
        (
            "const src=new Set([other]);src.length=2;src[1]=visit.bind(null,0);Array.prototype.reverse.call(src)",
            "visit Unknown",
        ),
    ] {
        let source = format!(
            r#"import {{useCallback}} from "react"
function guard(x){{}} function visit(x){{}} function other(x){{}}
const args={{0:visit,1:[],length:2}}
{setup}
Object.assign(args,src)
const apply=Function.prototype.apply.bind(useCallback)
const f=apply(null,args),token=7;guard(token)
f(token)"#
        );
        check_callback_arguments(&source, &[(8, &[outcome, "visit flow"])]);
    }
}

#[test]
fn forwarded_hooks_keep_insertions_separate_from_collection_entries_through_copies() {
    for collection in ["new Set([other])", "new Map([[0,other]])"] {
        for (setup, outcome) in [
            ("Object.assign(args,{...src})", "visit Covered"),
            ("Object.assign(args,Object.assign({},src))", "visit Covered"),
            (
                "Array.prototype.push.call(src,bound,[]);Object.assign(args,src)",
                "visit Unknown",
            ),
            (
                "Array.prototype.unshift.call(src,bound,[]);Object.assign(args,src)",
                "visit Unknown",
            ),
            (
                "Array.prototype.splice.call(src,0,0,bound,[]);Object.assign(args,src)",
                "visit Unknown",
            ),
            (
                "args.length=0;Array.prototype.push.call(args,bound,[])",
                "visit Unknown",
            ),
        ] {
            let source = format!(
                r#"import {{useCallback}} from "react"
function guard(x){{}} function visit(x){{}} function other(x){{}}
const args={{0:visit,1:[],length:2}},bound=visit.bind(null,0)
const src={collection}
{setup}
const apply=Function.prototype.apply.bind(useCallback)
const f=apply(null,args),token=7;guard(token)
f(token)"#
            );
            check_callback_arguments(&source, &[(8, &[outcome, "visit flow"])]);
        }
    }
}

#[test]
fn iteration_can_mutate_arrays_stored_in_platform_results_and_numeric_copies() {
    for setup in [
        "const rows=Array.from([[]]);rows[k]=a",
        "const rows=Array.of([]);rows[k]=a",
        "const rows=[[]];copy(rows,{0:a})",
    ] {
        let source = format!(
            r#"function guard(x){{}} function other(x){{}}
function copy(dst,src){{Object.assign(dst,src)}}
function run(k){{
    const a=[guard,other];{setup}
    for(const x of rows)x.shift()
    a[0](7)
}}
run(0)"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "guard Conservative PointsTo"),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|row| row.starts_with("guard Exact")),
            "{calls:?}"
        );
    }
}

#[test]
fn computed_array_reads_follow_writes_copied_from_other_objects() {
    for copy in [
        "Object.assign(a,{[k]:visit.bind(null,0)})",
        "Object.assign(a,{...{[k]:visit.bind(null,0)}})",
        "function copy(dst,src){Object.assign(dst,src)}copy(a,{[k]:visit.bind(null,0)})",
        "Object.assign(a,{get [k](){return visit.bind(null,0)}})",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run(k){{
    const a=[];a.open=visit;{copy}
    const f=a[k],token=7;guard(token);f(token)
}}
run("open")"#
        );
        check_callback_arguments(&source, &[(4, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn same_named_bindings_keep_independent_flow_sources_and_guard_identity() {
    let covered = &["visit Covered", "visit flow"][..];
    check_callback_arguments(
        r#"function guard(x){} function visit(x){}
export function run(){
    {const token=1;guard(token);visit(token)}
    {const token=2;guard(token);visit(token)}
    for(const f of [visit]){const token=3;guard(token);f(token)}
    for(const f of [visit]){const token=4;guard(token);f(token)}
    {const clean=5;guard(clean);visit(clean)}
}"#,
        &[
            (3, covered),
            (4, covered),
            (5, covered),
            (6, covered),
            (7, &["visit Covered"]),
        ],
    );

    let unknown = &["visit Unknown", "visit flow"][..];
    check_callback_arguments(
        r#"function guard(x){} function visit(x){}
export function run(token){
    guard(token)
    {const token=1;visit(token)}
    {const token=2;const alias=token;visit(alias)}
    try{throw 3}catch(token){visit(token)}
    visit(token)
}"#,
        &[(4, unknown), (5, unknown), (6, unknown), (7, covered)],
    );
}

#[test]
fn iteration_keeps_callbacks_written_under_computed_indices() {
    for iterable in [
        "a",
        "{[Symbol.iterator](){return a.values()}}",
        "{[Symbol.iterator](){return a[Symbol.iterator]()}}",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function run(i){{
    const a=[visit];a[i]=visit.bind(null,0)
    const jobs={iterable}
    for(const f of jobs){{const token=7;guard(token);f(token)}}
}}
run(1)"#
        );
        check_callback_arguments(&source, &[(5, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn iterator_values_do_not_include_unrelated_collection_properties() {
    for (collection, iterable) in [
        ("{*[Symbol.iterator](){yield visit}}", "jobs"),
        ("new Map([[0,visit]])", "jobs.values()"),
        ("new Set([visit])", "jobs.values()"),
        ("new Set([visit])", "jobs[Symbol.iterator]()"),
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}} function other(x){{}}
function run(i){{
    const jobs={collection};jobs[i]=other
    for(const f of {iterable}){{
        const token=7;guard(token);f(token)
    }}
}}
run(0)"#
        );
        // The unknown key can replace the iterator method itself. Check
        // only calls through yielded values, separately from that lookup.
        check_callback_arguments(&source, &[(5, &["visit Covered", "visit flow"])]);
    }
}

#[test]
fn descriptor_accessors_can_return_getters_with_bound_arguments() {
    let calls = edges(
        r#"function other(){}
export function install(k){Object.defineProperties({}, {[k]:{get:other}})}"#,
        &[],
    );
    assert!(
        !calls.iter().any(|row| row.starts_with("other ")),
        "{calls:?}"
    );
    for get in [
        "get get(){return pick.bind(null,visit.bind(null,0))}",
        "get get(){return pick.bind(null).bind(null,visit.bind(null,0))}",
        "get:pick.bind(null,visit.bind(null,0))",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}} function pick(f){{return f}}
function dispatch(f){{const token=7;guard(token);f(token)}}
function run(i){{
    const a={{length:2}}
    Object.defineProperties(a,{{[i]:{{get get(){{return ()=>visit}}}},[i+1]:{{{get}}}}})
    Array.from(a,dispatch)
}}
run(0)"#
        );
        check_callback_arguments(&source, &[(2, &["visit Unknown", "visit flow"])]);
    }
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){} function pick(f){return f}
function dispatch(f){const token=7;guard(token);f(token)}
function run(i){
    const a={length:2}
    Object.defineProperties(a,{[i]:{value:visit},[i+1]:{get get(){return pick.bind(null,other)}}})
    Array.from(a,dispatch)
}
run(0)"#,
        &[(
            2,
            &["other Covered", "other flow", "visit Covered", "visit flow"],
        )],
    );
}

#[test]
fn named_iterator_mutations_use_the_iterated_receiver() {
    for install in [
        "a[key]=take",
        "Object.defineProperty(a,key,{value:take})",
        "function put(obj,fn){obj[key]=fn} put(a,take)",
        "Object.assign(Array.prototype,{[key]:take})",
    ] {
        let source = format!(
            r#"import {{ save }} from "pkg"
function localGuard(){{}} function skip(){{}} function* take(){{yield this.shift()}}
export function App(){{return <button onClick={{()=>{{
    const a=[localGuard,skip],key=Symbol.iterator; {install}; const [first]=a;
    a[0]();save()
}}}}/>}}"#
        );
        assert_uncertain_handler_guards(&source, 5..=5);
    }
    let source = r#"function guard(x){} function visit(x){} function skip(x){}
function* take(){yield this.shift()}
function run(){const a=[guard,skip], key=Symbol.iterator;a[key]=take;
    const [first]=a;const token=5;a[0](token);visit(token)}
run()"#;
    let calls = edges(source, &[]);
    assert!(
        calls.iter().any(|row| row == "guard Conservative PointsTo"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|row| row.starts_with("guard Exact")),
        "{calls:?}"
    );
    check_callback_arguments(source, &[(4, &["visit Unknown", "visit flow"])]);
}

#[test]
fn computed_array_reads_keep_replacement_values_alongside_original_elements() {
    for write in [
        "a[k]=visit.bind(null,0)",
        "function put(a,i,f){a[i]=f} put(a,k,visit.bind(null,0))",
        "a.named=visit.bind(null,0);k='named'",
        "Object.defineProperty(a,k,{get:()=>visit.bind(null,0)})",
        "Object.defineProperties(a,{[k]:{get:()=>visit.bind(null,0)}})",
    ] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
function app(k){{const a=[visit];{write};
    const f=a[k],token=5;guard(token);f(token)}}
app(0)"#
        );
        check_callback_arguments(&source, &[(3, &["visit Unknown", "visit flow"])]);
    }
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function app(k){const a=[visit];a[k]=other;const f=a[k],token=5;guard(token);
    f(token)}
app(0)"#,
        &[(
            3,
            &["other Covered", "other flow", "visit Covered", "visit flow"],
        )],
    );
}

#[test]
fn computed_array_calls_in_handlers_keep_the_same_inputs_as_extracted_callbacks() {
    for call in ["a[k](token)", "const f=a[k];f(token)", "a[k]?.(token)"] {
        let source = format!(
            r#"function guard(x){{}} function visit(x){{}}
export function App(k){{return <button onClick={{()=>{{
    const a=[visit];a.cb=visit.bind(null,0)
    const token=5;guard(token)
    {call}
}}}}/>}}"#
        );
        check_callback_arguments(&source, &[(5, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn computed_array_calls_through_parameters_keep_possible_replacements() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function invoke(a,k){const token=5;guard(token);a[k](token)}
function stable(a,k){const token=5;guard(token);a[k](token)}
function named(a,k){const token=5;guard(token);a[k](token)}
function app(k){
    const a=[visit];a[k]=visit.bind(null,0);invoke(a,k)
    stable([visit],k)
    const b=[visit];b.cb=other;named(b,"cb")
}
app(0)"#,
        &[
            (2, &["visit Unknown", "visit flow"]),
            (3, &["visit Covered", "visit flow"]),
            (
                4,
                &["other Covered", "other flow", "visit Covered", "visit flow"],
            ),
        ],
    );
}

#[test]
fn returned_builtin_iterators_contribute_bound_alternatives() {
    for method in [".values()", "[Symbol.iterator]()"] {
        for read in [
            "for(const f of a){const token=5;guard(token);f(token)}",
            "const [f]=a;const token=5;guard(token);f(token)",
        ] {
            let source = format!(
                r#"function guard(x){{}} function visit(x){{}}
function* direct(){{yield visit}}
function app(i){{
    const a={{[Symbol.iterator](){{return i?direct():[visit.bind(null,0)]{method}}}}}
    {read}
}}
app(0)"#
            );
            check_callback_arguments(&source, &[(5, &["visit Unknown", "visit flow"])]);
        }
    }
}

#[test]
fn forwarded_hooks_read_descriptor_values_and_installed_getters_at_the_selected_index() {
    for descriptor in [
        "{get(){return visit.bind(null,0)}}",
        "{value:visit.bind(null,0)}",
        "{get get(){return ()=>visit.bind(null,0)}}",
        "Object.create({get(){return visit.bind(null,0)}})",
    ] {
        let source = format!(
            r#"import {{useCallback}} from "react"
function guard(x){{}} function visit(x){{}} function other(x){{}}
function app(i){{
    const args={{0:visit,1:[],length:2}}
    Object.defineProperties(args,{{[i]:{descriptor},1:{{get(){{return other}}}},label:{{get(){{return other}}}}}})
    const apply=Function.prototype.apply.bind(useCallback)
    const f=apply(null,args),token=5;guard(token)
    f(token)
}}
app(0)"#
        );
        check_callback_arguments(&source, &[(8, &["visit Unknown", "visit flow"])]);
    }
}

#[test]
fn array_from_reads_the_getter_returned_by_a_descriptor_accessor() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function invoke(f){const token=5;guard(token);f(token)}
function app(i){
    const a={length:2}
    Object.defineProperties(a,{
        [i]:{value:visit},
        [i+1]:{get get(){return ()=>visit.bind(null,0)}},
        label:{get get(){return ()=>other}}
    })
    Array.from(a,invoke)
}
app(0)"#,
        &[(2, &["visit Unknown", "visit flow"])],
    );
}

#[test]
fn computed_array_reads_preserve_callback_and_receiver_alternatives() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){}
function read(f){const token=5;guard(token);f(token)}
function reverse(f){const token=5;guard(token);f(token)}
function write(f){const token=5;guard(token);f(token)}
export function App(i){
    const a=[visit.bind(null,0)], b=[visit];
    Array.from({[i]:visit,get 1(){return a[i]},length:2},read)
    Array.from({[i]:visit.bind(null,0),get 1(){return b[i]},length:2},reverse)
    const list={[i]:visit,length:1}, rows=[list];
    rows[i][0]=visit.bind(null,0)
    Array.from(list,write)
}
App(0)"#,
        &[
            (2, &["visit Unknown", "visit flow"]),
            (3, &["visit Unknown", "visit flow"]),
            (4, &["visit Unknown", "visit flow"]),
        ],
    );
}

#[test]
fn array_from_uses_indexed_descriptor_getters_and_ignores_named_getters() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function mixed(f){const token=5;guard(token);f(token)}
function direct(f){const token=5;guard(token);f(token)}
export function App(i){
    const a={[i]:visit,length:2}, b={[i]:visit,length:1}
    Object.defineProperties(a,{[i+1]:{get(){return visit.bind(null,0)}}})
    Object.defineProperties(b,{label:{get(){return other}}})
    Array.from(a,mixed)
    Array.from(b,direct)
}
App(0)"#,
        &[
            (2, &["visit Unknown", "visit flow"]),
            (3, &["visit Covered", "visit flow"]),
        ],
    );
}

#[test]
fn forwarded_hook_results_keep_computed_argument_values() {
    check_callback_arguments(
        r#"import {useCallback} from "react"
function visit(x){}
export function App(i){
    const apply=Function.prototype.apply.bind(useCallback)
    const cb=apply(null,{[i]:visit,1:[],length:2})
    const token=5
    cb(token)
}
App(0)"#,
        &[(7, &["visit Violation", "visit flow"])],
    );
}

#[test]
fn inherited_iterator_yields_reach_destructuring_and_loops_in_handlers() {
    for replacement in [
        "Object.assign(Array.prototype,{[Symbol.iterator]:function*(){yield skip}})",
        "let done=false;Object.getPrototypeOf([].values()).next=()=>done?{done:true}:(done=true,{value:skip})",
    ] {
        for read in [
            "const [check]=[guard];check(token);visit(token)",
            "for(const check of [guard]){check(token);visit(token)}",
        ] {
            let source = format!(
                r#"function guard(x){{}} function skip(x){{}} function visit(x){{}}
{replacement}
export function App(){{return <button onClick={{()=>{{const token=5;{read}}}}}/>}}"#
            );
            let calls = edges(&source, &[]);
            assert!(
                calls.iter().any(|row| row == "skip Conservative PointsTo"),
                "{source} {calls:?}"
            );
            assert!(
                !calls.iter().any(|row| row.starts_with("guard Exact")),
                "{source} {calls:?}"
            );
            check_callback_arguments(&source, &[(3, &["visit Unknown", "visit flow"])]);
        }
    }
}

#[test]
fn iterator_yields_retain_bound_arguments_even_at_heuristic_precision() {
    let rule = HOOK_ARGUMENT_RULE.replace(
        "query.max_paths = 32;",
        "query.minimum_precision = PolicyPrecision::Heuristic;",
    );
    let source = r#"import {replace} from "./replace"
function guard(x){} function visit(x){}
function invoke(f){const token=5;guard(token);f(token)}
export function App(i){replace(visit);const a=[];a[i]=visit;CALL}"#;
    for replacement in [
        "Object.assign(Array.prototype,{[Symbol.iterator]:function*(){yield f.bind(null,0)}})",
        "const copy=Object.assign;copy(Array.prototype,{[Symbol.iterator]:function*(){yield f.bind(null,0)}})",
        "const key=Symbol.iterator;Object.assign(Array.prototype,{[key]:function*(){yield f.bind(null,0)}})",
        "let done=false;Object.getPrototypeOf([].values()).next=()=>done?{done:true}:(done=true,{value:f.bind(null,0)})",
    ] {
        let module = format!("export function replace(f){{{replacement}}}");
        let files = [("replace.ts", module.as_str())];
        for call in ["Array.from(a,invoke)", "invoke(...[visit])"] {
            let source = source.replace("CALL", call);
            let findings = check_rule(&source, &files, &rule);
            assert_eq!(
                findings,
                ["visit Unknown", "visit flow"],
                "{source} {replacement}"
            );
        }
    }
    check_callback_arguments(
        r#"function guard(x){} function visit(x){}
function invoke(f){const token=5;guard(token);f(token)}
export function App(i){Array.from({[i]:visit,length:1,*[Symbol.iterator](){yield visit.bind(null,0)}},invoke)}"#,
        &[(2, &["visit Unknown", "visit flow"])],
    );
}

#[test]
fn returning_an_array_from_a_prototype_method_does_not_yield_its_contents() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function invoke(f){const token=5;guard(token);f(token)}
export function App(k){
    Object.assign(Array.prototype,{[k]:()=>[other]})
    Object.assign(Array.prototype,{[Symbol.toStringTag]:()=>[other]})
    Array.from([visit],invoke)
}
App("tag")"#,
        &[(2, &["visit Covered", "visit flow"])],
    );
}

#[test]
fn named_prototype_copies_preserve_default_spread_violations() {
    check_callback_arguments(
        r#"function visit(x){}
function invoke(f){const token=5;f(token)}
Object.assign(Array.prototype,{tag:1})
Object.assign(Object.prototype,{tag:1})
Array.prototype.next=()=>5
invoke(...[visit])"#,
        &[(2, &["visit Violation", "visit flow"])],
    );
}

#[test]
fn array_from_reads_index_descriptors_without_treating_named_properties_as_elements() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function replaced(f){const token=5;guard(token);f(token)}
function mixed(f){const token=5;guard(token);f(token)}
function created(f){const token=5;guard(token);f(token)}
function named(f){const token=5;guard(token);f(token)}
function install(list,map){Object.defineProperties(list,map)}
export function App(k){
    const a={0:visit,length:1}
    Object.defineProperties(a,{[k]:{value:visit.bind(null,0)}})
    Array.from(a,replaced)
    const b={get 0(){return visit},length:2}
    const map={[k+1]:{get value(){return visit.bind(null,0)}}}
    install(b,{...map})
    Array.from(b,mixed)
    const c=Object.create({get 0(){return visit},length:2},{[k+1]:{value:other}})
    Array.from(c,created)
    const d={get 0(){return visit},length:1}
    Object.defineProperties(d,{named:{value:visit.bind(null,0)}})
    Array.from(d,named)
}
App(0)"#,
        &[
            (2, &["visit Unknown", "visit flow"]),
            (3, &["visit Unknown", "visit flow"]),
            (
                4,
                &["other Covered", "other flow", "visit Covered", "visit flow"],
            ),
            (5, &["visit Covered", "visit flow"]),
        ],
    );
}

#[test]
fn successive_binds_displace_later_arguments_only_on_the_rebound_path() {
    check_callback_arguments(
        r#"function guard(x){} function visit(x){} function other(x){}
function dispatch(_,f){const token=5;f(token)}
function send(_,f){const token=5;f(token)}
function mixed(_,f){const token=5;f(token)}
export function App(flag){
    const run=dispatch.bind(null,1).bind(null,visit);
    const xs=[other,visit];
    run(...xs);
    xs.push(other);
    run(...xs);
    send.bind(null,1).bind(null,visit)(other);
    const inner=mixed.bind(null,1);
    (flag?inner:inner.bind(null,visit))(other);
}"#,
        &[
            (2, &["visit Violation", "visit flow"]),
            (3, &["visit Violation", "visit flow"]),
            (
                4,
                &[
                    "other Violation",
                    "other flow",
                    "visit Violation",
                    "visit flow",
                ],
            ),
        ],
    );
}

#[test]
fn captured_dispatchers_can_reveal_more_bound_calls() {
    let report = check_report(
        r#"import {useCallback} from "react";
function guard(x){} function visit(x){} function other(x){} function unused(){}
function send(f){const token=5;guard(token);f(token)}
function sendBound(f){const token=5;guard(token);f(token)}
function outer(g){g(other)}
function middle(g){g(other)}
function start(g){g(other)}
export function App(){
    const run=useCallback(outer.bind(null,send.bind(null,visit)),[]);
    run(unused);
    const inner=sendBound.bind(null,visit.bind(null,0));
    const o={run:start.bind(null,middle.bind(null,inner))};
    o.run(unused);
}"#,
        &[],
        HOOK_ARGUMENT_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in [3, 4] {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        let expected: &[&str] = if line == 3 {
            &["visit Covered", "visit flow"]
        } else {
            &["visit Unknown"]
        };
        assert_eq!(messages, expected, "line {line}: {rows:?}");
    }
}

#[test]
fn written_arguments_follow_the_whole_bound_prefix() {
    let report = check_report(
        r#"import {useCallback} from "react";
function guard(x){} function visit(x){} function other(x){} function noop(){}
function dispatch(a,b,c,d,e){const token=5;guard(token);
    d(token);
    e(token);
}
function single(a,b,c,d){const token=5;
    d(token);
}
function method(a,b,c,d,e){const token=5;guard(token);
    d(token);
    e(token);
}
function direct(a,b,c,d,e,f,g){const token=5;guard(token);
    f(token);
    g(token);
}
function rebound(a,b,c,d,e){const token=5;guard(token);
    d(token);
    e(token);
}
function literals(a,b,c,d,e){const token=5;guard(token);
    e(token);
}
export function App(){
    const h=useCallback(dispatch.bind(null,noop,1,2,visit),[]);
    h(other);
    const k=useCallback(single.bind(null,noop,1,2,visit),[]);
    k(other);
    const o={run:method.bind(null,1,2,3,visit.bind(null,0))};
    o.run(other);
    const g=direct.bind(null,noop,1,2,3,4,visit);
    g(other);
    const chained=useCallback(rebound.bind(null,noop).bind(null,1).bind(null,2,visit),[]);
    chained(other);
    useCallback(literals.bind(null,1,2,3,4),[])(other);
}"#,
        &[],
        HOOK_ARGUMENT_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in [4, 5, 8, 11, 12, 15, 16, 19, 20, 23] {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        let expected: &[&str] = match line {
            4 | 15 | 19 => &["visit Covered", "visit flow"],
            8 => &["visit Violation", "visit flow"],
            11 => &["visit Unknown"],
            _ => &["other Covered", "other flow"],
        };
        assert_eq!(messages, expected, "line {line}: {rows:?}");
    }
}

#[test]
fn fixed_argument_spreads_keep_unguarded_calls_visible() {
    for call in [
        "invoke(...[visit],other)",
        "invoke.bind(null,...[visit])(other)",
        "const a=[visit];invoke(...a,other)",
        "const a=[visit];invoke.call(null,...a,other)",
        "const a=[visit];invoke.bind(null,...a)(other)",
        "const a=[visit];useCallback(invoke.bind(null,...a),[])(other)",
        "invoke(...[],visit,...[],other)",
    ] {
        let source = format!(
            r#"import {{useCallback}} from "react";
function visit(){{}} function other(){{}}
function invoke(a,f){{const token=5; f(token)}}
export function App(){{{call}}}"#
        );
        let calls = edges(&source, &[]);
        let candidates: Vec<_> = calls
            .iter()
            .filter(|row| row.starts_with("visit ") || row.starts_with("other "))
            .map(String::as_str)
            .collect();
        assert_eq!(
            candidates,
            ["other Conservative PointsTo"],
            "{call}: {calls:?}"
        );
        let findings = check_rule(&source, &[], HOOK_ARGUMENT_RULE);
        assert!(
            findings.iter().any(|row| row == "other Violation"),
            "{call}: {findings:?}"
        );
        assert!(
            !findings.iter().any(|row| row.starts_with("visit ")),
            "{call}: {findings:?}"
        );
    }
}

#[test]
fn fixed_spreads_keep_positions_through_bound_targets_and_hooks() {
    let report = check_report(
        r#"import {useCallback} from "react";
function visit(){} function fresh(){}
function run(f,g){
    f();
    const cb=useCallback.bind(null,f)([]);
    cb();
    const viaList=Function.prototype.apply.bind(useCallback)(null,[f,[]]);
    viaList();
    g();
}
const args=[visit.bind(null,0),fresh];
run(...args);
run(...[visit.bind(null,0),fresh]);"#,
        &[],
        EDGE_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in [4, 6, 8, 9] {
        let messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        let target = if line == 9 { "fresh" } else { "visit" };
        assert_eq!(
            messages,
            [format!("{target} Conservative PointsTo")],
            "{rows:?}"
        );
    }
}

#[test]
fn replacing_the_inherited_iterator_blocks_a_positional_guard_proof() {
    let source = r#"import {replace} from "./replace";
function guard(x){} function visit(x){}
function invoke(f){const token=5;guard(token);f(token)}
export function App(){replace(visit);invoke(...[visit])}"#;
    let files = [(
        "replace.ts",
        r#"export function replace(f){
const proto=Array.prototype;
proto[Symbol.iterator]=function*(){yield f.bind(null,0)}
}"#,
    )];
    let calls = edges(source, &files);
    assert!(
        calls.iter().any(|row| row == "visit Heuristic PointsTo"),
        "{calls:?}"
    );
    let findings = check_rule(source, &files, HOOK_ARGUMENT_RULE);
    assert!(
        !findings.iter().any(|row| row == "visit Covered"),
        "{findings:?}"
    );
}

#[test]
fn exported_spread_inputs_can_change_in_an_importer() {
    let source = r#"import {replace} from "./replace";
function guard(x){} function visit(x){} function other(x){}
export const args=[visit];
function invoke(f,g){const token=5;guard(token);f(token);g(token)}
export function App(){replace();invoke(...args,other)}"#;
    let files = [(
        "replace.ts",
        r#"import {args} from "./main";
export function replace(){args.unshift(args[0].bind(null,0))}"#,
    )];
    let calls = edges(source, &files);
    assert_eq!(
        calls
            .iter()
            .filter(|row| *row == "visit Heuristic PointsTo")
            .count(),
        2,
        "{calls:?}"
    );
    let findings = check_rule(source, &files, HOOK_ARGUMENT_RULE);
    assert!(
        !findings.iter().any(|row| row == "visit Covered"),
        "{findings:?}"
    );
}

#[test]
fn copied_iterators_and_replaced_next_methods_block_positional_guard_proofs() {
    for replacement in [
        "Object.assign(Array.prototype,{[Symbol.iterator]:function*(){yield f.bind(null,0)}})",
        "Object.getPrototypeOf([][Symbol.iterator]()).next=()=>({done:true})",
    ] {
        let source = r#"import {replace} from "./replace";
function guard(x){} function visit(x){}
function invoke(f){const token=5;guard(token);f(token)}
export function App(){replace(visit);invoke(...[visit],visit.bind(null,0))}"#;
        let module = format!("export function replace(f){{{replacement}}}");
        let files = [("replace.ts", module.as_str())];
        let calls = edges(source, &files);
        assert!(
            calls.iter().any(|row| row == "visit Heuristic PointsTo"),
            "{replacement}: {calls:?}"
        );
        let findings = check_rule(source, &files, HOOK_ARGUMENT_RULE);
        assert!(
            !findings.iter().any(|row| row == "visit Covered"),
            "{replacement}: {findings:?}"
        );
    }
}

#[test]
fn fixed_spread_positions_do_not_close_shifted_mutation_targets() {
    for (replacement, call) in [
        ("", "first(...[b],a)"),
        ("yield b", "second(...[],a,b)"),
        ("", "first.bind(null,...[b])(a)"),
        ("yield b", "second.call(null,...[],a,b)"),
    ] {
        let source = format!(
            r#"function old(){{}} function fresh(){{}}
function first(x){{x.reverse()}} function second(x,y){{y.reverse()}}
export function App(){{return <button onClick={{()=>{{
    const a=[old,fresh],b=[];
    const saved=Array.prototype[Symbol.iterator];
    Array.prototype[Symbol.iterator]=function*(){{{replacement}}};
    try{{{call}}}finally{{Array.prototype[Symbol.iterator]=saved}}
    a[0]();
}}}}/>}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|row| row == "old Conservative PointsTo"),
            "{call} {calls:?}"
        );
        assert!(
            !calls.iter().any(|row| row.starts_with("old Exact")),
            "{call} {calls:?}"
        );
    }
}

#[test]
fn stored_spread_in_a_bound_prefix_leaves_later_slots_heuristic() {
    let calls = edges(
        r#"import {useCallback} from "react";
function visit(){} function other(){} function noop(){}
function run(a,b,c,d,e){d();e()}
export function App(flag){
    const prefix=flag?[visit]:[];
    const k=useCallback(run.bind(null,noop,1,2,...prefix),[]);
    k(other);
}"#,
        &[],
    );
    for name in ["visit", "other"] {
        let found = calls
            .iter()
            .filter(|row| row.starts_with(name))
            .collect::<Vec<_>>();
        assert_eq!(found.len(), 2, "{calls:?}");
        assert!(
            found.iter().all(|row| row.ends_with(" Heuristic PointsTo")),
            "{calls:?}"
        );
    }
}

#[test]
fn copied_local_functions_and_forwarded_callbacks_keep_both_argument_roles() {
    let report = check_report(
        r#"import {useCallback} from "react";
function guard(x){} function id(v){return v}
function bind(v){return v.call.bind(v,null,0)}
function make(transform){
    function visit(x){}
    const f=transform(visit);
    return ()=>{const token=5;guard(token);f(token)}
}
make(id)();make(bind)();
function handle(x){}
export function App(flag){
    const token=handle.call.bind(handle,null,0);
    const target=useCallback.bind(null,handle)([]);
    const rows=[1];if(flag)rows.map=target;
    guard(token);
    rows.map(token);
}"#,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Trace argument roles", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>, data: DataFlow<'_>, _graph: CallGraph<'_>) -> RuleResult {
    for name in ["visit","handle"] {
        let mut query = GuardQuery::new(EventPattern::call(name), GuardPattern::call_any(["guard"]));
        query.argument_binding = Some(ArgumentBinding::new(0,0));
        for result in control.guard_outcomes(query) {
            ctx.report(Diagnostic::info(ctx.rule_id(), result.file(), result.range(), format!("{name} {:?}", result.outcome())));
        }
        let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::call_argument(name,0));
        flow.minimum_precision = PolicyPrecision::Heuristic;
        for hit in data.forbidden(flow) {
            ctx.report(hit.diagnostic(ctx.rule_id(), format!("{name} flow")));
        }
    }
    Ok(())
}
"#,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for (line, name) in [(7, "visit"), (16, "handle")] {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        assert_eq!(
            messages,
            [format!("{name} Unknown"), format!("{name} flow")],
            "{rows:?}"
        );
    }
}

#[test]
fn forwarded_callbacks_reach_scheduled_and_synchronous_consumers() {
    let files = [(
        "callbacks.ts",
        r#"function dangerous(){} function visit(){dangerous()}
export const handler=visit.call.bind(visit,null,0);"#,
    )];
    for usage in [
        "return <button onClick={handler}/>",
        "setTimeout(handler,0)",
        "[1].map(handler)",
        "useEffect(handler,[])",
        "const cb=useCallback(handler,[]);cb()",
    ] {
        let source = format!(
            r#"import {{handler}} from "./callbacks";import {{useCallback,useEffect}} from "react";
export function App(){{{usage}}}"#
        );
        assert_reaches_dangerous(&source, &files);
    }
    let uncalled = r#"import {handler} from "./callbacks";import {useCallback} from "react";
export function App(){useCallback(handler,[])}"#;
    let hits = check_rule(
        uncalled,
        &files,
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check uncalled useCallback", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, calls: Calls<'_>) -> RuleResult {
    let mut query = ReachQuery::new(EventPattern::call("dangerous"));
    query.roots = vec![EventPattern::call("App")];
    for hit in calls.forbidden_reachable(query) {
        ctx.report(hit.diagnostic(ctx.rule_id(), "reached"));
    }
    Ok(())
}
"#,
    );
    assert!(
        hits.is_empty(),
        "uncalled useCallback reached dangerous: {hits:?}"
    );
}

#[test]
fn captured_hook_results_retain_the_original_spread_evidence() {
    let report = check_report(
        r#"import {useCallback} from "react";
import {bindHook} from "./hook";
function visit(){} function fresh(){}
function run(f,g){
    f();
    const cb=useCallback.bind(null,f)([]);
    cb();
    const alt=useCallback(f,[]);
    alt();
    const viaList=Function.prototype.apply.bind(useCallback)(null,[f,[]]);
    viaList();
    const imported=bindHook(f)([]);
    imported();
}
const args=[visit.bind(null,0),fresh];
if (Math.random()) args.reverse();
run(...args);"#,
        &[(
            "hook.ts",
            r#"import {useCallback} from "react";
export function bindHook(f){return useCallback.bind(null,f)}"#,
        )],
        EDGE_RULE,
    );
    let rows = diagnostics_for_rule(&report, "local/boundary");
    for line in [5, 7, 9, 11, 13] {
        let mut messages: Vec<_> = rows
            .iter()
            .filter(|d| d["range"]["start_line"] == line)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        messages.sort_unstable();
        assert_eq!(
            messages,
            ["fresh Heuristic PointsTo", "visit Heuristic PointsTo"],
            "line {line}: {rows:?}"
        );
    }
}

#[test]
fn bound_target_evidence_preserves_the_spread_tier() {
    let calls = edges(
        r#"function visit(){} function other(){}
function run(f,g){ f(); g() }
const args=[visit.bind(null,0),other];if(Math.random()) args.reverse();run(...args)"#,
        &[],
    );
    for target in ["visit", "other"] {
        let candidates = calls
            .iter()
            .filter(|s| s.starts_with(target))
            .collect::<Vec<_>>();
        assert_eq!(candidates.len(), 2, "{calls:?}");
        assert!(
            candidates
                .iter()
                .all(|s| s.ends_with(" Heuristic PointsTo")),
            "{calls:?}"
        );
    }
}

#[test]
fn helper_installed_bound_apply_can_reorder_array_targets() {
    let nested = r#"import {save} from "pkg";
function localGuard(){} function fresh(){}
function reverse(){return Function.prototype.call.bind(Reflect.apply,null,Array.prototype.reverse)}
function write(){return Function.prototype.call.bind(Reflect.apply,null,Reflect.set,null)}
export function App(){return <>
<button onClick={()=>{const a=[localGuard,fresh];const op=reverse();op(a,[]);a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];const op=write();op([a,0,fresh]);a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];const rev=Function.prototype.call.bind(Array.prototype.reverse);const op=Function.prototype.bind.call(rev,null,a);op();a[0]();save()}}/>
<button onClick={()=>{const a=[localGuard,fresh];function make(){return Function.prototype.call.bind(Function.prototype.call,Reflect.set,null)}make()(a,0,fresh);a[0]();save()}}/>
</>}"#;
    assert_uncertain_handler_guards(nested, 6..=9);
    let source = r#"import {save} from "pkg";
function localGuard(){} function fresh(){}
function install(obj){obj.values=Reflect.apply.bind(null,Array.prototype.reverse)}
export function App(){return <button onClick={()=>{
    const a=[localGuard,fresh],b=[];install(b);b.values(a,[]);a[0]();save()
}}/>}"#;
    assert_uncertain_handler_guards(source, 5..=5);
    for (binding, args) in [
        (
            "obj.values=Function.prototype.call.bind(Reflect.set,null).bind(null,{})",
            "0,fresh,a",
        ),
        (
            "obj.values=Function.prototype.call.bind(Reflect.set,null,{},0)",
            "fresh,a",
        ),
        (
            "const f=Reflect.apply.bind(null,Array.prototype.reverse);obj.values=f.bind(null,a)",
            "[]",
        ),
        (
            "obj.values=Reflect.apply.bind(null,Reflect.set,null,[a,0,fresh])",
            "",
        ),
        (
            "const f=Reflect.apply.bind(null,Reflect.set,null);obj.values=f.bind(null,[a,0,fresh])",
            "",
        ),
        (
            "const f=Reflect.apply.bind(null,Reflect.set);obj.values=f.bind(null,null)",
            "[a,0,fresh]",
        ),
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard(){{}} function fresh(){{}}
function install(obj,a){{{binding}}}
export function App(){{return <button onClick={{()=>{{
    const a=[localGuard,fresh],b=[];install(b,a);b.values({args});a[0]();save()
}}}}/>}}"#
        );
        assert_uncertain_handler_guards(&source, 5..=5);
    }
}

#[test]
fn conditional_array_overrides_leave_the_inherited_method_possible() {
    let source = r#"import {save} from "pkg";
function localGuard(){} function visit(){}
export function App(flag){return <>
<button onClick={()=>{const a=[1];if(flag)a[Symbol.iterator]=localGuard;a[Symbol.iterator]();save()}}/>
<button onClick={()=>{const a=[1];if(flag)a.values=localGuard;a.values();save()}}/>
<button onClick={()=>{const a=[1];if(flag)a.map=localGuard;a.map(visit);save()}}/>
<button onClick={()=>{const a=[1];const b=a;if(flag)b.keys=localGuard;a.keys();save()}}/>
<button onClick={()=>{function replace(x){if(flag)x.slice=localGuard}const a=[1];replace(a);a.slice();save()}}/>
</>}"#;
    assert_uncertain_handler_guards(source, 4..=8);
    let calls = edges(source, &[]);
    assert!(
        calls.iter().any(|c| c == "visit Conservative PointsTo"),
        "{calls:?}"
    );
    let own = edges("function local(){} const o={values:local}; o.values()", &[]);
    assert!(own.iter().any(|c| c == "local Exact PointsTo"), "{own:?}");
}

#[test]
fn iterator_and_jsx_factory_inputs_can_be_mutated_before_indexed_calls() {
    for statement in [
        "const React={createElement(t,p){p.obj.a.reverse()}}; <div obj={{a}}/>;",
        "function copy(o){return {...o}} const React={createElement(t,p){p.obj.a.reverse()}}; <div obj={copy({a})}/>;",
        "function copy(o){const {...c}=o;return c} <div obj={copy({a})}/>;",
        "function copy(o){return Object.assign({},o)} <div obj={copy({a})}/>;",
        "const React={createElement(t,p){p.obj.a.reverse()}}; <div obj={Object.create({a})}/>;",
        "const React={createElement(t,p){p.get().reverse()}}; <div get={()=>a}/>;",
        "const React={createElement(t,p){p.a.reverse()}}; <div {...{a}}/>;",
        "const React={createElement(t,p,c){c.reverse()}}; <div>{a}</div>;",
        "const rows={*[Symbol.iterator](){yield {a}}}; for(const row of rows)row.a.reverse();",
        "const rows={a,*[Symbol.iterator](){yield this.a}}; for(const row of rows)row.reverse();",
        "const React={createElement(t,p){p.a.reverse()}}; <div a={a}/>;",
        "const rows={*[Symbol.iterator](){yield a}}; for(const row of rows)row.reverse();",
        "const old=Array.prototype[Symbol.iterator]; Array.prototype[Symbol.iterator]=function*(){yield a}; try{Array.prototype.reverse.call(...[])}finally{Array.prototype[Symbol.iterator]=old}",
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
export function App() {{ const a=[localGuard,fresh];
{statement} a[0]();save() }}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
}

fn sanitizer_findings(source: &str) -> Vec<String> {
    check_rule(
        source,
        &[],
        r#"use polint::sdk::prelude::*;
#[polint::rule(id = "local/boundary", description = "Check a possible barrier", severity = "info")]
pub(crate) fn boundary(ctx:&mut RuleCtx<'_>, _graph:CallGraph<'_>, data:DataFlow<'_>) -> RuleResult {
    let mut flow = FlowQuery::new(SourcePattern::secret_like(["token"]), SinkPattern::logger());
    flow.minimum_precision = PolicyPrecision::Heuristic;
    flow.barriers = BarrierPattern::call_any(["clean"]);
    for item in data.forbidden(flow) {
        ctx.report(item.diagnostic(ctx.rule_id(), "unsanitized"));
    }
    Ok(())
}
"#,
    )
}

#[test]
fn callable_setter_arguments_cannot_establish_a_sanitizer() {
    let calls = sanitizer_findings(
        r#"function clean(x){return 0} function fresh(x){return x}
export function App(x=1){return <button onClick={()=>{
 const token=x, a=[clean,fresh];
 const o=Object.create({set p(get){get().reverse()}});
 o.p=()=>a;
 console.log(a[0](token))
}}/>}
export function Wrapped(x=1){return <button onClick={()=>{
 const token=x, a=[clean,fresh];
 const o=Object.create({set p(get){const b=[get];b[0]().reverse()}});
 o.p=()=>a;
 console.log(a[0](token))
}}/>}
export function Computed(x=1){return <button onClick={()=>{
 const token=x, a=[clean,fresh];
 const o=Object.create({set p(get){const b={get};let k="get";b[k]().reverse()}});
 o.p=()=>a;
 console.log(a[0](token))
}}/>}"#,
    );
    assert_eq!(calls, ["unsanitized", "unsanitized", "unsanitized"]);
}

#[test]
fn enum_member_stores_can_bypass_later_initializers() {
    let calls = guard_results(
        r#"import {save} from "pkg";
function localGuard(){return 2}
export function reverse(){try{enum E{A=({toString(){throw 1}} as any),B=localGuard()}}catch{}save()}
export function auto(){try{enum E{A,B=localGuard()}}catch{}save()}
export function numeric(){try{enum E{A=1,B=localGuard()}}catch{}save()}
"#,
    );
    assert_eq!(calls, ["03 Violation", "04 Violation", "05 Violation"]);
    let lines = cleanup_lines(
        r#"function begin(){return 1} function release(){return 2}
export function run(){const bad={toString(){throw 1}} as any; enum E{Start=begin(),A=bad,End=release()}}
"#,
    );
    assert_eq!(lines, [2]);
}

#[test]
fn computed_setter_callbacks_in_enum_initializers_can_change_guard_targets() {
    let source = r#"import {save} from "pkg";
function localGuard() {} function fresh() {}
enum E { A=(()=>{
 const a=[localGuard,fresh];const o=Object.create({set x(get){const b={get};let k="get";b[k]().reverse()}});o.x=()=>a;a[0]();save();return 1
})() }"#;
    assert_uncertain_handler_guards(source, 4..=4);
}

#[test]
fn local_jsx_factories_connect_props_to_captured_state() {
    let source = r#"/** @jsx h */
import {save} from "pkg"; function localGuard() {} function fresh() {}
const registry={cur:localGuard}; function h(tag, props){ if(props) registry.cur=props.v; return null }
export function render(){ <div v={fresh}/>; registry.cur(); save() }
export function later(){ registry.cur(); save() }"#;
    assert_uncertain_handler_guards(source, 4..=5);
    let calls = edges(source, &[]);
    assert!(
        calls.contains(&"h Conservative Model".to_owned()),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"fresh Conservative PointsTo".to_owned()),
        "{calls:?}"
    );

    for (factory, invocation) in [
        (
            "function h(t,p){if(p && p.pick)p.pick(store)}",
            "<div pick={s=>s.a.reverse()}/>",
        ),
        (
            "function h(t,p){p.pick(store)}",
            "<div {...{pick:s=>s.a.reverse()}}/>",
        ),
        (
            "function h(t,p,c){c(store)}",
            "<div>{s=>s.a.reverse()}</div>",
        ),
        ("function h(t,p,c){c(store)}", "<>{s=>s.a.reverse()}</>"),
        ("function h(){return store}", "(<div/>).a.reverse()"),
    ] {
        let source = format!(
            r#"/** @jsx h */
import {{save}} from "pkg"; function localGuard() {{}} function fresh() {{}}
const a=[localGuard,fresh], store={{a}}; {factory}
export function render(){{ {invocation}; a[0](); save() }}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
    }
    let source = r#"import {save} from "pkg"; function localGuard() {} function fresh() {}
export function render(){ const a=[localGuard,fresh], o={a,f(){return this.a}};
const React={createElement(t,p){p.f.call(o).reverse()}};
<div f={o.f}/>; a[0](); save() }"#;
    assert_uncertain_handler_guards(source, 4..=4);
}

#[test]
fn jsx_factory_lookup_uses_the_lexical_receiver_and_keeps_unrelated_calls_exact() {
    let source = r#"// @jsx runtime.make
function stable() {} function fresh() {} function outer() {}
const runtime={make:outer};
export function render(){const a=[stable,fresh];const runtime={make:inner};
 function inner(t,p){this.cur=p.v} <div v={fresh}/>; a[0](); }"#;
    let calls = edges(source, &[]);
    assert!(
        calls.contains(&"inner Conservative Model".to_owned()),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"stable Exact PointsTo".to_owned()),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|c| c.starts_with("outer ")), "{calls:?}");
}

#[test]
fn jsx_factory_pragmas_keep_competing_lexical_targets() {
    for (directive, wrapper) in [
        ("// @jsx h", "React"),
        ("/** @JSX ui.createElement */ /* @jsx h */", "ui"),
        ("/** @jsx h */ /* @jsx ui.createElement */", "ui"),
    ] {
        let source = format!(
            r#"{directive}
import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
function h(t,p,a,b){{b();save()}}
function createElement(t,p,a,b){{h(t,p,b,a)}} const {wrapper}={{createElement}};
export function App(){{return <div>{{fresh}}{{localGuard}}</div>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
        let calls = edges(&source, &[]);
        for expected in [
            "fresh Conservative PointsTo",
            "createElement Conservative Model",
            "h Conservative Model",
        ] {
            assert!(calls.iter().any(|c| c == expected), "{directive} {calls:?}");
        }
    }
}

#[test]
fn jsx_factory_child_positions_account_for_unicode_indentation() {
    for space in ["\u{a0}", "\u{200b}", "\u{feff}", "\u{3000}", "\u{2028}"] {
        let source = format!(
            r#"/** @jsx h */
import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
function h(t,p,a,b){{b();save()}}
export function App(){{return <div>
{space}{{localGuard}}{{fresh}}</div>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|c| c == "fresh Conservative PointsTo"),
            "{space:?} {calls:?}"
        );
    }
    for (text, expected) in [
        ("\n  ", "fresh"),
        (" ", "localGuard"),
        ("&#9;", "localGuard"),
        ("\n &amp;\n", "localGuard"),
        ("&#10;text", "localGuard"),
    ] {
        let source = format!(
            r#"/** @jsx h */
function localGuard() {{}} function fresh() {{}}
function h(t,p,a,b){{b()}}
export function App(){{return <div>{text}{{localGuard}}{{fresh}}</div>}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.contains(&format!("{expected} Exact PointsTo")),
            "{text:?} {calls:?}"
        );
    }
}

#[test]
fn jsx_factory_decoding_can_remove_text_before_a_callback() {
    for text in ["&#10;", "&#xA;", "\n  &#32;\n  ", "&#13;&#9;"] {
        let source = format!(
            r#"/** @jsx h */
import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
function h(t,p,a,b){{b();save()}}
export function App(){{return <div>{text}{{localGuard}}{{fresh}}</div>}}"#
        );
        assert_uncertain_handler_guards(&source, 4..=4);
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|c| c == "fresh Conservative PointsTo"),
            "{text:?} {calls:?}"
        );
    }
    // Dropping either the entity or the Unicode indentation makes fresh
    // the fourth child. Keeping or dropping both selects localGuard.
    let mixed = r#"/** @jsx h */
import {save} from "pkg";
function localGuard() {} function fresh() {}
function h(t,p,a,b,c,d){d();save()}
export function App(){return <div>&#10;{1}
SPACE{localGuard}{fresh}{localGuard}</div>}"#
        .replace("SPACE", "\u{a0}");
    assert_uncertain_handler_guards(&mixed, 4..=4);
    let calls = edges(&mixed, &[]);
    assert!(
        calls.iter().any(|c| c == "fresh Conservative PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn jsx_factory_reachability_includes_late_directives_and_decoded_children() {
    for source in [
        r#"import {x} from "pkg";
/** @jsx q */
function dangerous() {} function q(t,p,a){a()}
export function App(){return <div>{dangerous}</div>}"#,
        r#"/** @jsx h */
function dangerous() {} function h() {} function q(t,p,a){a()}
export function App(){return <div>{dangerous}</div>}
// @jsx q"#,
        r#"/** @jsx h */
function dangerous() {} function h(t,p,x,y){y()}
export function App(){return <div>{1}&#10;&#32;{dangerous}</div>}"#,
        r#"function dangerous() {} function q(t){t()}
export function App(){return <></>}
// @jsx q
// @jsxFrag dangerous"#,
    ] {
        assert_reaches_dangerous(source, &[]);
    }
}

#[test]
fn jsx_factory_reachability_respects_local_react_path_mappings() {
    let source = r#"import * as React from "react";
function dangerous() {}
export function App(){return <div>{dangerous}</div>}"#;
    let files = [
        (
            "../tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":".","paths":{"react":["./src/local.ts"]},"jsx":"react"}}"#,
        ),
        ("local.ts", "export function createElement(t,p,cb){cb()}"),
    ];
    let calls = edges(source, &files);
    assert_eq!(
        calls,
        [
            "createElement Conservative Model",
            "dangerous Conservative PointsTo"
        ]
    );
    assert!(edges(source, &[]).is_empty());
    assert_reaches_dangerous(source, &files);
}

fn assert_reaches_dangerous(source: &str, files: &[(&str, &str)]) {
    let hits = check_rule(
        source,
        files,
        r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Trace local calls", severity = "info")]
pub(crate) fn boundary(ctx: &mut RuleCtx<'_>, calls: Calls<'_>) -> RuleResult {
    let mut query = ReachQuery::new(EventPattern::call("dangerous"));
    query.roots = vec![EventPattern::call("App")];
    for hit in calls.forbidden_reachable(query) {
        ctx.report(hit.diagnostic(ctx.rule_id(), "reachable"));
    }
    Ok(())
}
"#,
    );
    assert_eq!(hits, ["reachable"]);
}

#[test]
fn jsx_factory_lookup_uses_the_runtime_scope_of_each_site() {
    for other in [
        "function Other() {interface React {} return <div>{fresh}</div>}",
        "function Other() {type React=string; return <div>{fresh}</div>}",
        "function Other<React>() {return <div>{fresh}</div>}",
        "function Other() {const enum React { X } return <div>{fresh}</div>}",
        "function Other() {const enum React { X } {const enum React { Y } return <div>{fresh}</div>}}",
        "function Other() {function React():void; return <div>{fresh}</div>}",
        "function Other(x=<div>{fresh}</div>) {const React={createElement(){}}}",
        "const Other=(x=<div>{fresh}</div>)=>{const React={createElement(){}}}",
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
function createElement(t,p,cb){{cb();save()}}
const React={{createElement}};
{other}
export function App(){{<div>{{localGuard}}</div>; Other()}}"#
        );
        assert_uncertain_handler_guards(&source, 3..=3);
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|c| c == "fresh Conservative PointsTo"),
            "{other} {calls:?}"
        );
    }
    let findings = sanitizer_findings(
        r#"function clean(x){return 0} function fresh(x){return x}
function createElement(t,p,cb){const token=p; console.log(cb(token))}
const React={createElement};
function Other(){interface React {} return <div>{fresh}</div>}
export function App(){<div>{clean}</div>; Other()}"#,
    );
    assert_eq!(findings, ["unsanitized"]);
}

#[test]
fn jsx_factory_lookup_stops_at_runtime_values_and_keeps_erasable_fragment_alternatives() {
    for binding in ["enum React { X }", "const React={createElement(){}};"] {
        let source = format!(
            r#"function first() {{}} function second() {{}}
const React={{createElement(t,p,cb){{cb()}}}};
function Other() {{{binding} return <div>{{second}}</div>}}
export function App(){{<div>{{first}}</div>; Other()}}"#
        );
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|c| c == "first Exact PointsTo"),
            "{binding} {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("second ")),
            "{binding} {calls:?}"
        );
    }

    let source = r#"/** @jsx h */
/** @jsxFrag F */
import {save} from "pkg";
function localGuard() {} function fresh() {}
function h(tag){tag();save()}
const F=fresh;
function Other(){const enum F { X } return <></>}
export function App(){h(localGuard); Other()}"#;
    assert_uncertain_handler_guards(source, 5..=5);
    let calls = edges(source, &[]);
    assert!(
        calls.iter().any(|c| c == "fresh Conservative PointsTo"),
        "{calls:?}"
    );
}

#[test]
fn jsx_factory_directives_can_read_the_enclosing_receiver() {
    let source = r#"/** @jsx this.make */
import {save} from "pkg";
function localGuard() {} function fresh() {}
function h(t,p,a,b){b();save()}
const React={createElement:h};
const ui={make(t,p,a,b){h(t,p,b,a)},render(){return <div>{fresh}{localGuard}</div>}};
export function App(){return ui.render()}"#;
    assert_uncertain_handler_guards(source, 4..=4);
    let calls = edges("", &[("view.jsx", source)]);
    for target in [
        "fresh Conservative PointsTo",
        "localGuard Conservative PointsTo",
    ] {
        assert!(calls.iter().any(|c| c == target), "{calls:?}");
    }
}

#[test]
fn decorators_on_erased_fields_can_mutate_their_arguments() {
    for member in [
        "abstract x: string",
        "declare x: string",
        "abstract [key()]: string",
    ] {
        let source = format!(
            r#"import {{save}} from "pkg";
function localGuard() {{}} function fresh() {{}}
function replace(o){{o.f=fresh;return (_target,_key)=>{{}}}}
function key(){{return 'x'}}
export function App(){{
 const o={{f:localGuard}};
 abstract class C {{ @replace(o) {member}; }}
 o.f(); save()
}}"#
        );
        assert_uncertain_handler_guards(&source, 8..=8);
        let calls = edges(&source, &[]);
        assert!(
            calls.iter().any(|c| c == "fresh Conservative PointsTo"),
            "{member} {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.starts_with("replace ")),
            "{member} {calls:?}"
        );
    }
    let guards = guard_results(
        r#"import {save} from "pkg";
function localGuard(){return ()=>{}}
export function App(){abstract class C {@localGuard() abstract x:string} save()}"#,
    );
    assert_eq!(guards, ["03 Violation"]);
}

#[test]
fn sdk_call_graph_exposes_all_five_edge_precision_and_recall_fixes() {
    let source = r#"import { useCallback } from "react";

function unusedHookTarget() { return 0; }
function usedHookTarget() { return 1; }
function consumeHook(fn) { return fn(); }

class Base {
    #secret() { return 10; }
    runSecret() { return this.#secret(); }
    label() { return 11; }
}
class Sub extends Base {
    #secret() { return 20; }
    runSubSecret() { return this.#secret(); }
    label() { return 21; }
}
class Left {
    work() { return this.step(); }
    step() { return 30; }
}
class Right {
    work() { return this.step(); }
    step() { return 31; }
}

function firstVal() { return 40; }
function secondVal() { return 41; }
let mutableFn = firstVal;
const snapshotFn = mutableFn;
mutableFn = secondVal;

function targetForApply(cb) { return cb(); }
function applyForwarder() { return targetForApply.apply(null, arguments); }
function positionalForwarder(tag) { return arguments[1](); }
function argCb() { return 50; }
function posCb() { return 51; }

function tableA() { return 60; }
function tableB() { return 61; }
const table = { a: { validator: tableA }, b: { validator: tableB } };

export function App(flag: boolean, key: string) {
    useCallback(unusedHookTarget, []);
    const wrapped = useCallback(usedHookTarget, []);
    consumeHook(wrapped);
    new Sub().runSecret();
    new Sub().runSubSecret();
    (flag ? new Left() : new Right()).work();
    let localMutable = firstVal;
    const localSnapshot = localMutable;
    localMutable = secondVal;
    snapshotFn();
    localSnapshot();
    localMutable();
    applyForwarder(argCb);
    positionalForwarder("tag", posCb);
    const row = table[key];
    row.validator();
}
"#;
    let json = check_report(source, &[], EDGE_RULE);
    let diags = diagnostics_for_rule(&json, "local/boundary");
    let at_line = |line: u64| -> Vec<String> {
        let mut msgs: Vec<_> = diags
            .iter()
            .filter(|d| d["range"]["start_line"].as_u64() == Some(line))
            .map(|d| d["message"].as_str().unwrap().to_owned())
            .collect();
        msgs.sort();
        msgs
    };
    let line_of = |needle: &str| -> u64 {
        let idx = source.find(needle).expect("needle in source");
        (source[..idx].bytes().filter(|&b| b == b'\n').count() + 1) as u64
    };

    // 1. Passive useCallback never schedules unusedHookTarget; usedHookTarget is invoked in consumeHook.
    let unused_line = line_of("useCallback(unusedHookTarget");
    assert!(
        !at_line(unused_line)
            .iter()
            .any(|m| m.starts_with("unusedHookTarget ")),
        "useCallback must not schedule unusedHookTarget: {:?}",
        at_line(unused_line)
    );
    let consume_line = line_of("return fn();");
    assert!(
        at_line(consume_line)
            .iter()
            .any(|m| m == "usedHookTarget Conservative PointsTo"),
        "consumeHook must reach usedHookTarget: {:?}",
        at_line(consume_line)
    );

    // 2. Lexical private members stay separate between Base and Sub.
    let base_secret_line = line_of("return this.#secret();");
    assert_eq!(
        at_line(base_secret_line),
        vec!["Base.#secret Exact PointsTo".to_string()],
        "Base.runSecret calls only Base.#secret"
    );

    // 3. Paired receiver-method dispatch keeps Left.work -> Left.step and Right.work -> Right.step separate.
    let left_step_line = line_of("return this.step();");
    assert_eq!(
        at_line(left_step_line),
        vec!["Left.step Exact PointsTo".to_string()],
        "Left.work must reach only Left.step"
    );

    // 4. Ordered mutable local snapshot keeps snapshotFn/localSnapshot -> firstVal and localMutable -> secondVal.
    let snap_line = line_of("snapshotFn();");
    assert_eq!(
        at_line(snap_line),
        vec!["firstVal Exact PointsTo".to_string()],
        "snapshotFn must see only firstVal"
    );
    let local_snap_line = line_of("localSnapshot();");
    assert_eq!(
        at_line(local_snap_line),
        vec!["firstVal Exact PointsTo".to_string()],
        "localSnapshot must see only firstVal"
    );
    let mut_line = line_of("localMutable();");
    assert_eq!(
        at_line(mut_line),
        vec!["secondVal Exact PointsTo".to_string()],
        "localMutable must see only secondVal"
    );

    // 5. arguments forwarding carries argCb through applyForwarder, which keeps its
    // position, and posCb through positionalForwarder's arguments[1]() (positional -> Exact).
    let apply_cb_line = line_of("return cb();");
    assert!(
        at_line(apply_cb_line)
            .iter()
            .any(|m| m == "argCb Conservative PointsTo"),
        "applyForwarder must forward argCb into targetForApply: {:?}",
        at_line(apply_cb_line)
    );
    let pos_cb_line = line_of("return arguments[1]();");
    assert_eq!(
        at_line(pos_cb_line),
        vec!["posCb Exact PointsTo".to_string()],
        "positionalForwarder must resolve arguments[1]() to posCb"
    );

    // 6. Dynamic table read propagates nested row.validator() conservatively to tableA and tableB.
    let validator_line = line_of("row.validator();");
    let validator_msgs = at_line(validator_line);
    assert!(
        validator_msgs
            .iter()
            .any(|m| m == "tableA Conservative PointsTo")
            && validator_msgs
                .iter()
                .any(|m| m == "tableB Conservative PointsTo"),
        "row.validator() must reach tableA and tableB conservatively: {validator_msgs:?}"
    );
    assert!(
        !validator_msgs.iter().any(|m| m.contains(" Exact ")),
        "dynamic table read must stay conservative: {validator_msgs:?}"
    );

    // Also exercise CallGraph::{reachable, paths, callees, callers} and Calls reach queries
    // for passive useCallback vs its real consumer and the other four improvements.
    let reach_rule = r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/boundary", description = "Check call graph reachability", severity = "info")]
pub(crate) fn boundary(
    ctx: &mut RuleCtx<'_>,
    graph: CallGraph<'_>,
    functions: Functions<'_>,
    calls: Calls<'_>,
) -> RuleResult {
    let by_name = |name: &str| functions.iter().find(|f| f.name == name).map(|f| f.id);
    if let Some(app) = by_name("App") {
        let app_fn = functions.iter().find(|f| f.id == app).unwrap();
        let walk = CallGraphWalk::new(8);
        let reach = graph.reachable(app, walk);
        for target in ["unusedHookTarget", "usedHookTarget", "firstVal", "secondVal", "argCb", "posCb", "tableA", "tableB"] {
            let tid = by_name(target).unwrap();
            let status = if reach.contains(tid) { "reached" } else { "unreached" };
            let has_path = !graph.paths(app, tid, walk, 4).is_empty();
            let callers = graph.callers(tid).count();
            ctx.report(Diagnostic::info(
                ctx.rule_id(),
                ctx.file_path(app_fn.file),
                app_fn.span.diagnostic_range(),
                format!("{target} {status} path={has_path} callers={callers}"),
            ));
        }
        let unused_violations = calls
            .forbidden_reachable(ReachQuery::new(EventPattern::call("unusedHookTarget")))
            .len();
        let used_violations = calls
            .forbidden_reachable(ReachQuery::new(EventPattern::call("usedHookTarget")))
            .len();
        let app_callees = graph.callees(app).count();
        ctx.report(Diagnostic::info(
            ctx.rule_id(),
            ctx.file_path(app_fn.file),
            app_fn.span.diagnostic_range(),
            format!("calls_reach unused={unused_violations} used={used_violations} app_callees_nonempty={}", app_callees > 0),
        ));
    }
    Ok(())
}
"#;
    let reach_msgs = check_rule(source, &[], reach_rule);
    assert!(
        reach_msgs.contains(&"unusedHookTarget unreached path=false callers=0".to_string()),
        "passive useCallback must not make unusedHookTarget reachable: {reach_msgs:?}"
    );
    for target in [
        "usedHookTarget",
        "firstVal",
        "secondVal",
        "argCb",
        "posCb",
        "tableA",
        "tableB",
    ] {
        assert!(
            reach_msgs.iter().any(|m| m
                .starts_with(&format!("{target} reached path=true callers="))
                && !m.ends_with("callers=0")),
            "{target} must be reachable from App with at least one caller: {reach_msgs:?}"
        );
    }
    assert!(
        reach_msgs
            .iter()
            .any(|m| m == "calls_reach unused=0 used=1 app_callees_nonempty=true"),
        "Calls reach query must exclude passive useCallback and include real consumer: {reach_msgs:?}"
    );
}

/// The rule of the documentation: it reports an address that can lead anywhere, and
/// none that a filter of a query or a fixed beginning keeps on the site.
#[test]
fn an_app_can_ask_where_the_address_of_its_page_decides_where_a_link_goes() {
    let documentation = include_str!("../../../../docs/facts/data-flow.md");
    let (_, rule) = documentation
        .split_once("decides where a link or a navigation goes:\n\n```rust\n")
        .unwrap();
    let (rule, _) = rule.split_once("```\n").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_file(
        &root.join(".polint.toml"),
        r#"
[workspace]
include = ["src/**"]
[rules]
paths = [".polint/rules"]
[[rules.config]]
id = "local/page-address"
address_helpers = ["noteHref"]
"#,
    );
    let app = r##"import { createContext, useContext } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router-dom";
import type { OaizClient } from "@oaiz/sdk";

type Shared = { client: OaizClient };
type Filter = { op: "eq" | "gt"; column: string; value: string };
const Context = createContext<Shared | null>(null);

function useShared(): Shared {
  const shared = useContext(Context);
  if (shared === null) throw new Error("no client");
  return shared;
}

function narrow(request: any, filters: Filter[]) {
  let narrowed = request;
  for (const filter of filters) narrowed = narrowed[filter.op](filter.column, filter.value);
  return narrowed;
}

const noteHref = (id: string) => "/notes/" + id;

export function Note() {
  const { id } = useParams();
  const { client } = useShared();
  const read = async () => {
    const filters: Filter[] = [{ op: "eq", column: "id", value: id! }];
    const { data } = await narrow(client.from("notes").select("site"), filters).limit(1);
    window.location.assign(data[0].site);
  };
  return <p onClick={read}>
    <Link to={noteHref(id!)}>Note</Link>
    <a href={`/notes/${id}/parts`} title="x">Parts</a>
    <a href={URL.createObjectURL(new Blob([id!]))}>File</a>
  </p>;
}

export function SignedIn() {
  const [params] = useSearchParams();
  const navigate = useNavigate();
  const next = params.get("next") ?? "/";
  return <button onClick={() => navigate(next)}>Go on</button>;
}

export function clean(later: URL | null) {
  const address = new URL((later ?? window.location).href);
  window.history.replaceState(null, "", address);
  window.open(address);
}

const part = () => window.location.hash.slice(1);

export function hidden(path: string) {
  document.querySelector<HTMLAnchorElement>("#back")!.href = part();
  window.open("/home" === path ? part() : "/");
  window.open("/start".replace("/start", part()));
  window.open(`/start`.replace("/start", part()));
  window.open(`/${part()}`);
  (document as any).querySelector(`#row-${path}`).href = part();
  window.open(`/wait`)!.location.href = part();
  location.href = `/start`
    .replace("/start", part());
  const here = window.location;
  here.href = part();
}
"##;
    write_file(&root.join("src/main.tsx"), app);
    write_phase41_rule_pack(
        root,
        "mod rule;\nfn main() -> std::process::ExitCode {\n    \
         polint::runner::run_cli(vec![rule::page_address()])\n}\n",
        rule,
    );
    let json = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let mut lines: Vec<_> = diagnostics_for_rule(&json, "local/page-address")
        .iter()
        .map(|found| {
            let line = found["range"]["start_line"].as_u64().unwrap() as usize;
            app.lines().nth(line - 1).unwrap().trim()
        })
        .collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "(document as any).querySelector(`#row-${path}`).href = part();",
            r#"<a href={`/notes/${id}/parts`} title="x">Parts</a>"#,
            r##"document.querySelector<HTMLAnchorElement>("#back")!.href = part();"##,
            "here.href = part();",
            "location.href = `/start`",
            "return <button onClick={() => navigate(next)}>Go on</button>;",
            r#"window.open("/home" === path ? part() : "/");"#,
            r#"window.open("/start".replace("/start", part()));"#,
            "window.open(`/${part()}`);",
            r#"window.open(`/start`.replace("/start", part()));"#,
            "window.open(`/wait`)!.location.href = part();",
            "window.open(address);"
        ]
    );
}
