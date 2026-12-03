# Quick task 261203-rfn: remove the refined plan as a call-edge layer

Owner brief (T3, 2026-12-03), step 3 of
`research/package-graphs/ITERATION-2-RESEARCH.md`: remove the refined plan as
a call-edge layer if it still adds no target anywhere, and measure the speed
gain.

## Check first

After the first two steps, compare the `CallGraph` view of the base plan
(`syntax,call_graph,symbols,references`) with that of the refined plan
(`calls,control_flow,dataflow` added) on all 15 bench packages: targets,
precision and open sites per call site, and which algorithm each served row
names.

## Change

The one thing the refined plan adds to TypeScript and JavaScript call edges
is summary-assisted rows: a copy of each base target of a function whose
call-effects summary is present, at no stronger claim. Stop deriving them for
TypeScript and JavaScript sites. `Calls`, `ControlFlow`, `DataFlow` and
`Events` keep their providers.

## Verification

- A unit test that a TypeScript or JavaScript site gets no summary row.
- The per-site comparison again, and `make js-bench-compare --refined` for
  the cost of the refined plan before and after.
- fmt, clippy, the full suite, `make js-bench`.
