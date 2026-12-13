use super::*;

fn edges(source: &str, extra: &[(&str, &str)]) -> Vec<String> {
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
        r#"use polint::sdk::prelude::*;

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
"#,
    );
    let json = stdout_json(
        polint_cmd()
            .current_dir(root)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let mut messages: Vec<_> = diagnostics_for_rule(&json, "local/boundary")
        .into_iter()
        .map(|d| d["message"].as_str().unwrap().to_owned())
        .collect();
    messages.sort();
    messages
}

#[test]
fn package_edges_use_the_export_name_and_respect_lexical_shadowing() {
    let calls = edges(
        r#"import foo from "a";
import { run as start } from "@scope/pkg/tools";
import * as other from "b";
import { bad } from "@/local";
import type { Foo } from "types";
export function go() { foo(); foo.run(); start?.(); other.run(); bad(); require("c")(); require("c").run(); }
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
            "a#default.run Conservative Syntactic",
            "b#run Conservative Syntactic",
            "c#default Conservative Syntactic",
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
            "save Conservative Model"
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
            "react#useEffect Conservative Syntactic"
        ]
    );
}
