# Quick task 261203-wlk: turn off the old walker's name-match edges

Owner brief (T3, 2026-12-03), step 1 of
`research/package-graphs/ITERATION-2-RESEARCH.md`: turn off the old walker's
name-match edges and handle the two side effects the report names: 260 zod
edges that stop being exact-complete, and 25 heuristic-only edges that lose
their target. Rules: 0 wrong exact targets; nothing goes down per package and
tier, and a loss that stays is listed with its reason; no tuning on the
held-out packages; the result reaches rules through `CallGraph`.

## Why the walker hides edges

One walker row at a call site makes the whole site `Heuristic`
(`ts/points_to.rs`, the weakest call constraint decides the site). The value
flow finds the right functions at those sites, and they are reported in the
heuristic tier, which claims nothing.

## Change

1. Delete `ts/callable_flow/` and its projection into the semantic graph.
2. Side effect 1. An escaped module namespace object was treated as an
   object outside code writes, so a call through `import * as ns` lost its
   complete answer once `ns` was re-exported. Nothing can write a namespace
   object: mark it (`ConstraintKind::OutsideReadOnly`), keep its fields
   closed in the describe solve and in the points-to solve, and let what the
   fields hold escape as before.
3. Side effect 2. The lost edges are `this.x()` calls the walker matched by
   name. Give them their receivers from the value flow instead:
   - an accessor or a computed-key method of a class is a member of the
     class, so `this` in it is an instance;
   - an object outside code holds is a receiver of the methods it holds
     (`exports.a = function () { this.b() }`), read through a view when the
     object is only exported, so the object does not become writable.
4. `Object.assign(target, source)` with a source of unknown shape: a read of
   the target falls back to the source (a unit test showed the walker was the
   only producer of this edge).

## Verification

- Construct fixtures, one held out each: `esm-namespace`, `this-forms`,
  `class-features`.
- `CallGraph`-level tests in `ts/method_call_tests.rs`, a solver test, a
  stitch test.
- `make js-bench-compare` with and without types; `make js-bench`.
- `cargo fmt --check`, clippy `-D warnings`, the full suite against main.
