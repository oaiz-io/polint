# Quick task 261201-cls: class and prototype method calls without types

Owner brief (T3, 2026-12-01): raise polint's no-types call-graph recall on
class and prototype method calls through the existing `CallGraph` view, in
one pull request. Commander's refined exact + conservative recall at or above
65% (today 26.7%); no exact-tier precision loss, no recall loss, no held-out
tuning, no speed regression worth a blocker; regenerate the bench baseline.

## Root cause (measured on v0.5.8)

The value-flow lowering already describes classes: methods are stored on the
class's prototype object, `new` links an instance to it, and the describe
solve walks prototype chains. Two things keep that from answering method
calls in a package whose classes are constructed by its users:

1. An exported class is instantiated by outside code. Its methods escape, so
   their `this` holds only the unknown token, and a field loaded from the
   unknown token is unknown. `this.m()` therefore has no function in its
   callee set. The same holds for a method's parameters (`cmd.name()`,
   `helper.formatHelp()`): an outside value is never read as an instance of
   a class the package lets outside code construct.
2. A call site is "named" (the rows' callee replaces the earlier walker's)
   only when its callee set holds functions and nothing unknown. A site whose
   set held functions and an unknown value kept the walker's name-match
   answer, which is `Heuristic` (apart tier), and the rows' answer was moved
   to an internal call site no rule reads.

## Change (one answer per question; no new view)

In the describe solve (`ts/constraints/described.rs`) and its projection into
the points-to graph (`ts/semantic_graph_build/value_flow.rs`):

- An *outside instance* of a constructible function `F` exists once `F`
  reaches outside code and its `prototype` is read: an escaped object whose
  prototype link is `F.prototype`. It is `this` of `F` when outside code
  constructs with it.
- `this` of an escaped function stored on an object an outside instance
  inherits from holds that instance (methods of a class, `F.prototype.m =
  function`, subclasses through their prototype chain).
- A field loaded from an outside value (other than `this`) is also read from
  every outside instance.
- A site whose callee set holds functions beside an unknown value is named:
  its edges are conservative and the site stays open with its inflow reason.

Every value the change adds sits beside the unknown token, so no set it
touches becomes closed: no new exact claim, no complete claim from it.

## Verification

- Construct fixtures (one held out) for `this` method calls, a method called
  on a parameter, inheritance, and an ES5 prototype method.
- `make js-bench` regenerated; per-edge comparison main vs branch for every
  package and plan in exact-complete, exact, exact + conservative and any
  target: no observed edge lost. Wrong exact targets 0, false-complete 0, no
  "other targets and no unresolved marker" rows.
- Cost: `perf stat -e instructions`, wall time and peak RSS on commander,
  axios, async, pako and zod, base and refined, main vs branch interleaved.
- `cargo fmt --all --check`, clippy `-D warnings`, `cargo test --workspace
  --all-features --locked --no-fail-fast`.
