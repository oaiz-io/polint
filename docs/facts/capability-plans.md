# Capability Support

polint derives rule capabilities from typed fact-view parameters in
`#[polint::rule]` function signatures. This planning is an engine detail; normal
users should see it through `polint check` diagnostics rather than a separate
debug command.

## Supported Facts

Current rule-author fact views include:

- `SourceFiles<'_>` (use `files.in_scope(ctx.options())` to iterate files
  matching the rule's `files`, `allow_files`, and exact-path `allow` options, or
  `files.matching_globs(ctx.options())` when `allow` holds non-path values; keep
  `files.iter()` / `files.all()` when cross-file rules need out-of-scope sibling
  files)
- `ChangedFiles<'_>` (review rules)
- `Packages<'_>`
- `GoTypeDecls<'_>`
- `Imports<'_>`
- `ResolvedImports<'_>`
- `ModuleGraphFacts<'_>`
- `GoTests<'_>`
- `BranchObligations<'_>`
- `FileMetrics<'_>`
- `Functions<'_>`
- `FunctionMetrics<'_>`
- `ComplexityMetrics<'_>`
- `Symbols<'_>`
- `References<'_>`
- `StringLiterals<'_>`
- `JsxAttributes<'_>`
- `TsClasses<'_>`
- `TsComponents<'_>`

`References<'_>` implies symbol identity internally, so rules that request only
references still cause polint to derive the `symbols` capability needed to bind
resolved `ReferenceFact::target` values.

## Provider Scheduling and Parser Diagnostics

polint derives its provider schedule directly from the fact views requested by
active rules after profile, rule-selection, option, and hard-capability
filtering:

- `SourceFiles<'_>` and `ChangedFiles<'_>` load source files (and review diff
  metadata on `polint review`) without running language syntax parsers.
- Go-specific views (`Packages<'_>`, `GoTypeDecls<'_>`, `GoTests<'_>`,
  `BranchObligations<'_>`) schedule the Go syntax parser and source loading,
  without running the TypeScript parser.
- TypeScript-specific views (`TsComponents<'_>`, `TsClasses<'_>`,
  `JsxAttributes<'_>`) schedule the TypeScript syntax parser and source loading,
  without running the Go parser.
- Cross-language syntax views (`Functions<'_>`, `Imports<'_>`,
  `StringLiterals<'_>`, `Events<'_>`) and metric views (`FileMetrics<'_>`,
  `FunctionMetrics<'_>`, `ComplexityMetrics<'_>`) schedule both language syntax
  parsers (plus the metrics provider for metric views).
- Deeper semantic, graph, and policy views schedule their full transitive
  provider dependencies.

Because unused language parsers do not execute, source-only runs (including
`SourceFiles<'_>`-only and `ChangedFiles<'_>`-only rules) do not emit unrelated
`parser/go` or `parser/ts` syntax parse diagnostics for malformed files. File
load errors, oversized-file capability diagnostics, and parse diagnostics for
every parser actually requested by active rules are preserved. Running
`polint check` with no rule pack continues to run both language syntax parsers
so syntax diagnostics remain visible. Conversely, when a rule pack is loaded
with zero active rules (for example, after profile filtering, `--only-rule`,
or when every selected rule is blocked by an unsupported hard capability), no
analysis providers run.

Runtime blockers and `ctx.completeness()` are also evaluated against each
rule's own requested fact views, so a Go parser failure blocks rules that depend
on Go syntax without blocking a sibling rule that requests only
`SourceFiles<'_>`.

## Policy Query Preview Facts

v1.4 adds a small policy-query vocabulary to the public SDK:

See [policy-queries.md](policy-queries.md) for the shared policy-query syntax,
evidence, unknown, budget, and template semantics.

- `Events<'_>` derives capability `events`
- `Calls<'_>` derives capability `calls`
- `ControlFlow<'_>` derives capability `control_flow`
- `DataFlow<'_>` derives capability `dataflow`

`Events<'_>`, `Calls<'_>`, `ControlFlow<'_>`, and `DataFlow<'_>` are preview.
`Events<'_>` is syntax-first for direct call-event matching and upgrades when
deeper call facts are already present. `ControlFlow<'_>` uses refined call facts
and CFG-backed operation order for same-function guard/cleanup checks, with
MIR/source ordering only as fallback when CFG rows are absent. `Calls<'_>` and
`DataFlow<'_>` use the deeper provider-backed pipelines for reachable-call
checks and bounded source/sink/barrier data-flow checks. For Go sources,
`DataFlow<'_>` reads the typed frontend's flow programs instead of the
value-flow graph: on a scan with only Go sources a data-flow plan builds no
value-flow graph, and, when the typed frontend resolved the calls, no Go CFG
bodies, alias facts, domains or summaries unless `control_flow` needs them
(see [data-flow.md](data-flow.md#flows)). A rule can compile,
appear in
`polint inspect rule --format json`, show derived fact views, and execute
without `polint/capability` diagnostics when it requests these supported preview
views.

```rust
#[polint::rule(id = "local/no-secret-logs", description = "Secret logs", severity = "error")]
pub(crate) fn no_secret_logs(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let mut query = FlowQuery::new(
        SourcePattern::secret_like(["token", "password"]),
        SinkPattern::logger(),
    );
    query.barriers = BarrierPattern::call_any(["redact", "mask_secret"]);
    query.minimum_precision = PolicyPrecision::Heuristic;

    for violation in flow.forbidden(query) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "secret reaches logs"));
    }

    Ok(())
}
```

This is the only public query-object style for the preview surface:
`Query::new(required...)`, explicit option fields, one view method, and
`PolicyViolation::diagnostic(...)`.

Policy diagnostics share a normalized evidence header: `policy_query`,
`policy_query_version`, `query_digest`, `policy_status`, and
`policy_precision`. Cap-filtered unknown reports are supported for preview
policy capabilities through
`polint unknowns --cap events|calls|control_flow|dataflow --format json`.

## Call Graph, Go Type And Route Preview Facts

- `CallGraph<'_>` derives capability `call_graph` ([call-graph.md](call-graph.md))
- `GoTypes<'_>` derives capability `go_types`
  ([go-semantic-types.md](go-semantic-types.md))
- `Routes<'_>` derives capability `routes` ([routes.md](routes.md))

All three are preview. `CallGraph<'_>` exposes the resolved call edges (for Go,
the typed frontend's static, variable-type and class-hierarchy answers) without
the refinement steps behind `Calls<'_>`; `GoTypes<'_>` and `Routes<'_>` read
only the typed Go frontend. A rule can request any of them as
`Option<CallGraph<'_>>`, `Option<GoTypes<'_>>` or `Option<Routes<'_>>`: it then
runs with `None` when the capability is unavailable, instead of being skipped
with a `polint/capability` diagnostic. These three views are the only ones a
rule can request optionally.

## Reserved Capabilities

Reserved raw capabilities such as `cfg`, `coverage_facts`, and
`test_suite_metrics` must stay unsupported until a rule can consume real public
SDK facts for them. `Cfg<'_>` is not an alias for `ControlFlow<'_>`, and
`CallGraph<'_>` is not an alias for `Calls<'_>`. `DataFlow<'_>` is a policy
query view, not a raw graph view.

Rules that request unsupported or setup-missing hard capabilities produce
`polint/capability` diagnostics during `polint check` and are not executed with
placeholder facts.

## Completeness at Rule Execution

Capability support answers whether polint can provide a fact family. It does
not by itself prove that a particular run finished without truncation or
unknown regions. Rules can inspect `ctx.completeness()` for that distinction:

```rust
let status = ctx.completeness().status_for("calls");
if status != CapabilityCompletenessStatus::Complete {
    let reason = ctx
        .completeness()
        .reason_for("calls")
        .unwrap_or("completeness information is unavailable");
    // Report or annotate the policy result with `status.as_str()` and `reason`.
}
```

Each directly requested capability is reported as `complete`,
`budget_exceeded`, `provider_failed`, `degraded`, or `unknown`. Budget status
includes relevant provider stops and recorded solver/data-flow budget rows.
`degraded` always carries a reason from the unknown taxonomy. `unknown` means
the host could not prove completeness; a rule must not treat it as a clean
repository. `CompletenessView::is_complete()` checks every capability requested
by the current rule, and `budget_exceeded()` reports whether any of them hit a
budget.
