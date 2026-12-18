# Rule Fact Reference

These pages describe the fact families exposed through typed views exported by
`polint::sdk::prelude::*`, plus the `RuleCtx` helpers rules use to report
diagnostics.

Rule authors should treat these facts as the supported building blocks for
repo-local policies. The examples are only consumers of these facts, not special
internal entry points.

polint runs only the providers required by the active rules' fact views; in
particular, `SourceFiles<'_>`-only and `ChangedFiles<'_>`-only runs do not run
language parsers or emit unrelated syntax parse diagnostics (see
[Capability support](capability-plans.md#provider-scheduling-and-parser-diagnostics)).
For `polint review` runs where active rules request exclusively
`ChangedFiles<'_>` (and reporting, diff-gating, and config allow it), polint
validates and loads only eligible non-deleted changed files instead of walking
the repository, exposing their captured text via `ChangedFileRef::source()` and
`ChangedFiles::source(path)` (in this mode, unrelated directories outside
changed paths are not walked and `summary.rules[].files_in_scope` reflects the
loaded changed-only set; see [Changed files](changed-files.md)).

Indexed lookup helpers on fact views (such as `SourceFiles::by_path`, per-file
queries, specifier and import-ID lookups on `ResolvedImports<'_>`,
package/adjacency/reachability queries on `ModuleGraphFacts<'_>`, and path and
source lookups on `ChangedFiles<'_>`) build any supporting indexes lazily on
first use per analysis database without changing deterministic iteration order.
Unused indexes are never built. For repeated path-scope filtering inside a rule,
`SourceFiles::in_scope` and `SourceFiles::matching_globs` compile the rule's
path patterns once and keep `allow_files` (glob) distinct from `allow` (exact
path equality).

Promotion is explicit. Stable public rule-author views and preview policy,
call-graph and Go type views are listed below. Raw CFG, semantic graph,
solver/provider internals, evidence stores, effects/summaries, type/value/alias
facts, benchmarks, and eval reports stay private or reserved until they have
public SDK views, docs, temp-repo tests, bounded behavior, setup behavior,
cache/input proof, and no-leak proof. See
[`docs/API-VISIBILITY-PLAN.md`](../API-VISIBILITY-PLAN.md#phase-55-preview-promotion-audit)
for the current disposition table.

- [Functions](functions.md)
- [Metrics](metrics.md)
- [Imports](imports.md)
- [Resolved imports and module graph](resolved-imports.md)
- [Symbols and references](symbols-and-references.md)
- [Branches](branches.md)
- [Go tests](go-tests.md)
- [Go structural types](go-types.md)
- [Capability support](capability-plans.md)
- [TypeScript / JavaScript](ts-js.md)
- [Literals and JSX attributes](literals.md)
- [Changed files (review rules)](changed-files.md)

Preview policy-query references:

- [Policy query preview](policy-queries.md)
- [Events](events.md)
- [Calls](calls.md)
- [Control-flow policies](control-flow.md)
- [Data-flow policies](data-flow.md)

Preview graph and type references:

- [Call graph](call-graph.md)
- [Go types](go-semantic-types.md)
- [Routes](routes.md)

Reserved/internal references:

- [Reserved capability plans](capability-plans.md)
- [Diagnostic evidence limits](evidence.md)
