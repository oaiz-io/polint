//! Census of what polint's call-graph and data-flow views answer on a TS/JS app.
use polint::sdk::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;

#[polint::rule(id = "probe/ts-census", description = "Count TS call edges and flows", severity = "info")]
fn ts_census(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
    flow: DataFlow<'_>,
) -> RuleResult {
    let Some(anchor) = functions.iter().next() else { return Ok(()) };
    let syntactic_calls: usize = functions.iter().map(|f| f.calls.len()).sum();
    let mut by_tier: BTreeMap<String, usize> = BTreeMap::new();
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    let mut externals: BTreeMap<String, usize> = BTreeMap::new();
    let mut sites: BTreeSet<String> = BTreeSet::new();
    let mut exact_sites: BTreeSet<String> = BTreeSet::new();
    for edge in graph.edges() {
        *by_tier.entry(format!("{:?}/{:?}", edge.precision, edge.algorithm)).or_default() += 1;
        let site = format!("{:?}:{:?}", edge.file, edge.span);
        if edge.precision == CallEdgePrecision::Exact {
            exact_sites.insert(site.clone());
        }
        sites.insert(site);
        let kind = match edge.callee {
            CallGraphCallee::Function(_) => "function",
            CallGraphCallee::Symbol(_) => "symbol",
            CallGraphCallee::External(name) => {
                let head: String = name.split(['#', ':', '/']).take(2).collect::<Vec<_>>().join("/");
                *externals.entry(head).or_default() += 1;
                "external"
            }
            _ => "other",
        };
        *kinds.entry(kind).or_default() += 1;
    }
    let mut top: Vec<_> = externals.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1));
    top.truncate(15);
    let spec = FlowSpec::new()
        .source(FlowSource::call_result("fetch"))
        .sink(FlowSink::call("eval"));
    let answer = flow.flows(&spec);
    let mut query = FlowQuery::new(
        SourcePattern::secret_like(["token", "password", "apiKey"]),
        SinkPattern::logger(),
    );
    query.minimum_precision = PolicyPrecision::Heuristic;
    let forbidden = flow.forbidden(query).len();
    let summary = format!(
        "functions={} syntactic_calls={} sites_with_edge={} sites_with_exact_edge={} edges={:?} callee_kinds={:?} top_externals={:?} flows_answer={{flows:{} complete:{} unknowns:{:?}}} forbidden_secret_to_log={} completeness={:?}",
        functions.iter().count(), syntactic_calls, sites.len(), exact_sites.len(), by_tier, kinds, top,
        answer.flows.len(), answer.is_complete(), answer.unknowns, forbidden, ctx.completeness()
    );
    ctx.report(Diagnostic::info(ctx.rule_id(), ctx.file_path(anchor.file), anchor.span.diagnostic_range(), summary));
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![ts_census()])
}
