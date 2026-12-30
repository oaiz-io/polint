//! Census of what polint's deep Go views answer on a real repository.
use polint::sdk::prelude::*;
use std::collections::BTreeMap;
use std::process::ExitCode;

#[polint::rule(id = "probe/deep-census", description = "Count routes and call edges", severity = "info")]
fn deep_census(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
    routes: Routes<'_>,
) -> RuleResult {
    let Some(anchor) = functions.iter().next() else { return Ok(()) };
    let mut by_tier: BTreeMap<String, usize> = BTreeMap::new();
    let mut callee_kind: BTreeMap<&str, usize> = BTreeMap::new();
    for edge in graph.edges() {
        *by_tier.entry(format!("{:?}/{:?}", edge.precision, edge.algorithm)).or_default() += 1;
        let kind = match edge.callee {
            CallGraphCallee::Function(_) => "function",
            CallGraphCallee::Symbol(_) => "symbol",
            CallGraphCallee::External(_) => "external",
            _ => "other",
        };
        *callee_kind.entry(kind).or_default() += 1;
    }
    let (mut http, mut msg, mut path_ok, mut mw_ok, mut handler_resolved, mut handlers, mut auth) =
        (0, 0, 0, 0, 0, 0, 0);
    let mut frameworks: BTreeMap<&str, usize> = BTreeMap::new();
    for route in routes.iter() {
        match route.transport {
            RouteTransport::Http => http += 1,
            _ => msg += 1,
        }
        *frameworks.entry(route.framework).or_default() += 1;
        if route.path_complete {
            path_ok += 1
        }
        if route.middleware_complete {
            mw_ok += 1
        }
        if route.middleware().any(|m| m.name.contains("Auth")) {
            auth += 1
        }
        for h in route.handlers() {
            handlers += 1;
            if h.function.is_some() {
                handler_resolved += 1
            }
        }
    }
    let summary = format!(
        "functions={} routes_http={} routes_msg={} path_complete={} middleware_complete={} routes_with_auth_middleware={} handlers={} handlers_resolved={} routes_complete={} frameworks={:?} callee_kinds={:?} edges={:?} completeness={:?}",
        functions.iter().count(),
        http,
        msg,
        path_ok,
        mw_ok,
        auth,
        handlers,
        handler_resolved,
        routes.complete(),
        frameworks,
        callee_kind,
        by_tier,
        ctx.completeness()
    );
    ctx.report(Diagnostic::info(
        ctx.rule_id(),
        ctx.file_path(anchor.file),
        anchor.span.diagnostic_range(),
        summary,
    ));
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![deep_census()])
}
