---
status: complete
---

# Quick task 261201-cls: summary

## Root cause

The describe solve (`ts/constraints/described.rs`) never read a class or
constructor that outside code constructs as an instance. `this` of an escaped
method, and a parameter outside code fills, held only the unknown token, and a
field read from the unknown token is unknown, so `this.m()` and `cmd.name()`
had no function in their callee set. Separately, a site whose callee set held
functions beside an unknown value was never named, so it kept the old
walker's name-match answer (`Heuristic`, apart tier).

## Change

- An outside instance per constructible function outside code reaches and
  whose `prototype` the program reads. It inherits what `prototype` holds, is
  `this` of the constructor, and is `this` of every escaped function stored
  on an object on its prototype chain (class methods, `F.prototype.m`,
  subclasses).
- A field read from an unknown value through a parameter (or a binding a
  parameter is copied into) also reads the field from every outside instance.
- A site whose callee is read from such a receiver, with functions beside an
  unknown value, is named. The functions it holds are copied into the site's
  callee in the points-to graph: conservative edges, and the site stays open
  with its inflow. The instance itself never becomes a graph value, so nothing
  it holds flows on through parameters or returns.

Scoped by measurement: reading outside instances from every unknown value
opened ESM namespace reads (zod exact-complete −260) and spread `Heuristic`
precision through `fn.apply` (axios −3); reading them from call results cost
one typed-plan edge on axios. Both were removed.

## Results (`make js-bench`, TypeScript 5.9.3)

- commander refined exact + conservative 26.7% → 94.0%; pooled tune-set no-types
  exact + conservative 67.9% → 75.0% (floor 75% met); exact tier unchanged
  (47.5%).
- Per observed edge, main vs branch, every package (held-out included), every
  plan, in exact-complete, exact, exact + conservative and any target: 0 lost.
- Exact precision 100% everywhere; wrong exact targets 0; false-complete 0; no
  "other targets and no unresolved marker" rows. Held-out gate: no tier worse.
- Conservative precision drops where the new candidates name same-named
  methods of several classes (zod refined 87% → 67%, commander 100% → 94%);
  single-target conservative misses 0.
- Cost (interleaved, 5 runs, median): instructions −0.1% to +4.9%, peak RSS up
  to +11 MB (commander refined), wall within noise.
