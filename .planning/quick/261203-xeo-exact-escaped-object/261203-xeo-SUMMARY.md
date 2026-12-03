---
status: complete
---

# Quick task 261203-xeo: summary

## Change

- `EdgeClaim::ExactOpen(assumptions, inflow)`. `site_claim` gives it to a
  call site whose callee set holds one invocable function and whose inflows
  are `escaped_object` alone. The refined-call provider serves the edge as
  `Exact` with its assumptions (`sealed_bindings`, `within_budget`,
  `export_not_rewritten`, `prototype_closed`, `no_outside_field_write`) and
  keeps the site's open row.
- The describe solve records where it adds an unknown value for a reason
  other than outside code writing a held object's field, and exports the
  variables (`open_by_field`) and callees (`callee_open_by_field`) no such
  value reaches. Those callees are named, and the projection opens them
  through a read of a field of an escaped object instead of the open place.
- The lowering separates letting a value escape from the package writing an
  object in a way the rows cannot name (`rewrite`): computed-key stores and
  members, object spread, accessors, decorators, `eval`, `Object.assign` and
  `defineProperty` with unknown shapes. A read from such an object is open in
  the plain way.
- The solve marks every slot a store through an open base may write
  (`InflowSet::THROUGH_OPEN_STORE`); a set with the mark claims nothing
  exact.

## Why not the reported reason alone

Taking the most specific reported inflow, as the research prototype did,
gave tune exact +14 points with 0 wrong at executed sites. But those sets
also carried `outside_value`, and the existing soundness test
`partial_object_shapes_cannot_close_copied_fields` then claimed an exact
target for `Object.assign({}, cond ? {run: target} : unknown)`. The three
conditions above remove that class; the gain is +5.7 points on the tune set
and +10.0 on the held-out set.

## What the assumption still covers

Outside code handing the object to a function of the package that stores
under a computed key (`function set(o, k, v) { o[k] = v }`). The stitch
cannot see which key outside code passes. This is stated in
`CALL-EDGE-TIERS.md` and in the pull request for the owner to accept or not.
