# TS app call graph and honest data flow

Deliver OAIZ-4555 in one PR against main. Read the vision-gap report and data
from their research ref only. Preserve SDK signatures and keep analysis in the
existing engine. Use published package types as model evidence. Do not analyze
dependency bodies, stitch packages, add TS flow paths or expose user models.

## Independent work

1. **Lowering executor** — Lower for-of, switch, try, optional chaining,
   spread, break, continue, do-while, class expressions and dynamic imports
   into TS MIR. Check the resulting targets and open sites through
   `CallGraph::edges` and add bench construct cases for each.
2. **App bench executor** — Pin three to five public Vite React TS apps and
   split tune from held-out before tuning. Record their own tests using the
   existing recorder, extending Vitest/jsdom support as needed. Score observed
   calls against `CallGraph` by tier. Include per-app external and symbol edge
   counts and exact sites relative to `Functions` calls. Provide the same
   command for local checkouts with pooled-only output and no tracked data.
3. **Flow executor** — Make `DataFlow::flows` report `FlowUnknown::NoProgram`
   and incomplete answers for missing TS/JS programs, including mixed scope.
   Trace dominance dependencies and constrain `RuleCtx::completeness` budget
   labels to affected capabilities. Test TS, mixed and Go behavior.

## Integration and delivery

4. **Lead** — Resolve bare import calls to named `CallGraphCallee::External`
   targets even without installed packages. Use built-in model data and
   `ConstraintKind::ModelEdge` for SDK clients, React hooks and JSX events,
   query callbacks, router elements/loaders and fetch. Keep evidence and tiers
   explicit in `CallGraph`. Add JSX construct cases, one external temp-repo
   JSON CLI test per model, and document semantics and limits in call-graph
   facts. Explain or repair the express losses versus v0.5.9.
5. **Lead** — Measure public apps and pooled private apps, cold and warm cost,
   flow answers, JS package/tier deltas via `make js-bench-compare`, wrong
   exact targets, CPU, probes, Go taint and thin SDK builds. Investigate every
   change without tuning on held-out data. Keep private identifiers, paths and
   code out of tracked files and public reports.
6. **Lead** — Commit focused steps, run full checks before every push, and open
   the requested draft with decisions and measurements. Run the four requested
   reviewers in parallel per head, batch confirmed fixes and repeat. Record
   only the clean final review, verify green CI and mark ready without merging
   or releasing. Return the PR link, standard tables, app changes and decisions.
