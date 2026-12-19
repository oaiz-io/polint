use polint::sdk::prelude::*;
use std::collections::BTreeSet;

#[polint::rule(id = "bench/app", description = "Count app calls", severity = "info")]
fn app(ctx: &mut RuleCtx<'_>, functions: Functions<'_>, graph: CallGraph<'_>) -> RuleResult {
    let Some(anchor) = functions.iter().next() else {
        return Ok(());
    };
    let calls: usize = functions.iter().map(|f| f.calls.len()).sum();
    let mut exact = BTreeSet::new();
    let (mut edges, mut external, mut package_exports, mut symbols) = (0, 0, 0, 0);
    for edge in graph.edges() {
        edges += 1;
        if edge.precision == CallEdgePrecision::Exact {
            exact.insert((edge.file, edge.span.start_byte, edge.span.end_byte));
        }
        match edge.callee {
            CallGraphCallee::External(label) => {
                external += 1;
                if edge.algorithm == CallEdgeAlgorithm::Syntactic && label.contains('#') {
                    package_exports += 1;
                }
            }
            CallGraphCallee::Symbol(_) => symbols += 1,
            _ => {}
        }
    }
    ctx.report(Diagnostic::info(
        ctx.rule_id(),
        ctx.file_path(anchor.file),
        anchor.span.diagnostic_range(),
        format!(
            "{calls} {edges} {external} {symbols} {} {package_exports}",
            exact.len()
        ),
    ));
    Ok(())
}

#[polint::rule(
    id = "bench/flows",
    description = "Check TS flow coverage",
    severity = "info"
)]
fn coverage(ctx: &mut RuleCtx<'_>, functions: Functions<'_>, flow: DataFlow<'_>) -> RuleResult {
    let Some(anchor) = functions.iter().next() else {
        return Ok(());
    };
    let answer = flow.flows(
        &FlowSpec::new()
            .source(FlowSource::call_result("fetch"))
            .sink(FlowSink::call("eval")),
    );
    ctx.report(Diagnostic::info(
        ctx.rule_id(),
        ctx.file_path(anchor.file),
        anchor.span.diagnostic_range(),
        format!(
            "{} {}",
            usize::from(answer.is_complete()),
            usize::from(answer.unknowns.contains(&FlowUnknown::NoProgram))
        ),
    ));
    Ok(())
}

fn main() -> std::process::ExitCode {
    polint::runner::run_cli(vec![app(), coverage()])
}
