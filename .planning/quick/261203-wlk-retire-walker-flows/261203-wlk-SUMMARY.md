---
status: complete
---

# Quick task 261203-wlk: summary

## Change

- `ts/callable_flow/` (the walker that matched callees by name) and its
  projection into the semantic graph are deleted. A site the value flow
  answers is no longer made `Heuristic` by a walker row beside it.
- A module namespace object is marked as one outside code cannot write
  (`ConstraintKind::OutsideReadOnly`). The describe solve and the points-to
  solve keep its fields closed when outside code holds it; what the fields
  hold escapes as before. The stitch reads the mark from the stored
  constraints, and the package graph schema is 3.
- `this` of a function that reaches outside code also holds the objects
  outside code holds whose own fields or prototype chain hold the function.
  An object the package only exports is read through a view that inherits
  from it (`Token::Outside`), so the object does not become one outside code
  writes.
- An accessor or a computed-key method of a class is kept on the class under
  a field no read names, so `this` in it is an instance.
- `Object.assign(target, source)` with a source of unknown shape links the
  target to the source for field reads (`$copied`), apart from the prototype
  link.

## What the walker answered that nothing answers now

Listed in the pull request:

- 6 observed edges on one held-out package, found before only by a
  heuristic edge: `this.x()` calls whose target, or whose own function, is
  stored under a computed key (`obj[name] = function () {}`).
- In the unit tests: a value read from a rest parameter
  (`function f(...xs) { return xs[0]; }`), and `this.name()` in a method that
  leaves the package detached from its class.

## Notes

- Using the exported object itself as `this` made it count as escaped and
  cost 31 exact edges on five packages; the view fixed that. Reusing the
  prototype link for `Object.assign` widened real prototype chains and cost
  one exact `super(...)` edge on commander; the separate link fixed that.
- The precision of the exact + conservative tier falls on zod (85.4% to
  43.0%) because 1,859 targets the heuristic tier already held move into the
  conservative tier, 426 of them called by the run and almost all of the
  rest at a few wide sites the driver exercises in part. Precision of the "all" tier, which counted them before, moves by 0.4
  points.
- `tests/js-analysis-bench/function-keys.txt` gained the keys of construct
  cases added earlier that the list did not hold yet; the test only checks
  that no committed key disappears.

## Results (`make js-bench-compare` against `0c5fde1a`, TypeScript 5.9.3)

- Tune set, no types: exact 47.5% to 49.6%, exact + conservative 75.0% to
  89.0%, all 93.3% unchanged. Held-out: exact 32.3% unchanged, exact +
  conservative 88.1% to 92.4%, all 91.3% to 92.4%.
- 0 wrong exact targets. No observed edge left exact-complete, exact or
  exact + conservative on any package or plan.
- Heuristic edges, no types: tune 49,644 to 46,138 (the rest is async's rest
  and spread flow), held-out 334 to 4.
- CPU seconds summed over the 15 fact dumps: 35.1 to 35.0 without types,
  127.8 to 124.5 with types, measured at load 80 to 140.
- Full suite: the same 26 failures as `main` on the development host.
