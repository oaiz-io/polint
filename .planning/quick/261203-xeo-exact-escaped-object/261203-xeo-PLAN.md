# Quick task 261203-xeo: exact at a one-target site open only by an escaped object

Owner brief (T3, 2026-12-03), step 2 of
`research/package-graphs/ITERATION-2-RESEARCH.md`: claim exact at a
one-target site when its only open reason is an escaped object, under the
boundary assumption that no outside code writes the exported field; check the
assumption again at stitch and prove that check with tests. Rules: 0 wrong
exact targets, always; nothing goes down; no tuning on the held-out set.

## What "only open reason" has to mean

The solve reports the most specific inflow of a set. A set that reads a field
of an escaped object also carried `outside_value`, because the describe solve
handed every unknown value to the solve as one open place. So the reported
reason alone does not say the field is the only way in. The claim is made
only where that can be shown:

1. The describe solve records where it adds an unknown value for a reason
   other than outside code writing a held object's field, and exports the
   variables and callees no such value reaches. They are projected as a read
   of a field of an escaped object, so the solve sees `escaped_object` alone.
2. An object the package writes in a way the rows cannot name (computed key,
   source of unknown shape, accessor, decorator, `eval`) is marked as
   rewritten by the lowering; a read from it is open in the plain way.
3. A store through an open base marks every slot of its field; a set with
   the mark claims nothing exact.

## Change

- `EdgeClaim::ExactOpen(assumptions, inflow)`: an exact edge at a site that
  keeps its open row. `site_claim` gives it to a set with one invocable
  function whose inflows are `escaped_object` alone.
- The stitch solves the union again, so the claim is re-derived there.

## Verification

- Solver tests for the claim and its three exclusions; `CallGraph`-level
  tests; a stitch test where another package writes the field; construct
  fixtures (one held out).
- `make js-bench-compare`, `make js-bench`, fmt, clippy, the full suite.
