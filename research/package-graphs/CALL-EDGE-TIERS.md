# Call Edge Tiers and Assumptions (internal)

These are the semantics of refined call edges derived by the TypeScript /
JavaScript points-to solve. They are internal fact semantics: no SDK view
exposes them, and their shape may change. The closed lists they implement are
in [TIERS.md](TIERS.md).

## Tiers

Every call edge claims one tier, read from its `CallPrecision`:

| Precision | Tier | Claim |
|-----------|------|-------|
| `Exact`, `SetupAware` | exact | The call reaches this function, and no other where the site is complete. |
| `Conservative`, `Ambiguous` | conservative | The call may reach this function. |
| `Heuristic` | apart | Resolved from names; counted on its own. |
| `Unknown`, `Unsupported` | none | No claim. |

A site is **complete** when it has a resolved target and no unresolved row,
and **open** otherwise.

## What the solve claims per site

After the solve, each site whose callee set it derived gets one claim:

- **Exact**: the set is closed to values from outside the package, holds one
  function, and the solve had no budget event. Its edge has precision `Exact`
  and lists the assumptions below.
- **Complete**: the set is closed and holds several functions. The site
  reaches some of them and nothing else; each edge is `Conservative`.
- **Open**: a value the constraints do not describe reaches the set. Each
  edge is `Conservative`, and the site gets one unresolved row with reason
  `Inflow(kind)` and evidence `solver_open`, `inflow:<kind>`.
- **Exact and open**: the set holds one function, and the only way another
  value reaches it is code outside the package writing a field of an object
  it holds (`escaped_object` and no other kind). The edge is `Exact` and
  lists `sealed_bindings`, `within_budget`, `export_not_rewritten`,
  `prototype_closed` and `no_outside_field_write`; the site keeps its
  unresolved row, so it is exact and not complete. See "When an open site is
  still exact" below.
- **Unassigned**: any edge after a budget event, and edges of other solves
  (Go). The set's precision decides: flow-insensitive and locally
  flow-sensitive sets give `Conservative`, summary-projected and heuristic
  sets `Heuristic`. Edges from repo or framework models are `Conservative`.

An exact points-to edge must list at least one assumption, and only such an
edge lists any; validation rejects other edges, and the benchmark report stops
on them.

### Inflow kinds

How an outside value reaches a set, most specific first. A set reached in
several ways reports the first.

| Kind | Source |
|------|--------|
| `inward_parameter` | A parameter or rest parameter of a function code outside can call. |
| `inward_this` | `this` of a function code outside can call. |
| `escaped_object` | A field of an object code outside can write. |
| `open_result` | The result of a call whose callees the solve could not resolve. |
| `outside_value` | A place nothing in the package defines, such as an import. |

A set whose precision is already above locally flow-sensitive when it opens is
raised to `Heuristic` and records no inflow.

### Objects outside code holds

An object is *escaped* when code the constraints do not describe may hold it.
Such code may write any field of it, so a value read from one of its fields
is open with `escaped_object`. Two refinements:

- **An object outside code cannot write.** A module namespace object is
  written by its module alone: an assignment to one of its fields throws, and
  it takes no new field and no accessor. The frontend marks it
  (`ConstraintKind::OutsideReadOnly`); the solve lets what its fields hold
  escape with it and leaves the fields as the package wrote them. A call
  through `import * as ns` therefore stays exact and complete when `ns` is
  re-exported or passed to outside code. A CommonJS exports object is an
  ordinary object and has no such mark.
- **The receiver of a method outside code calls.** `this` of a function that
  reaches outside code holds the receivers outside code may call it on: an
  outside instance of each constructor whose prototype chain holds the
  function, and each object outside code holds whose own fields or prototype
  chain hold it (`exports.a = function () { this.b() }`). An object the
  package only exports is read through a view that inherits from it, so the
  method reads the object's fields and the object itself does not become one
  outside code writes. The functions found this way are conservative
  candidates at a site that stays open with `inward_this`.

### A callee read from an array by an unfolded index

`o[k](...)` with a key the rows cannot fold reads one element of `o` when `o`
is an array. The elements are conservative candidates beside the unknown value
the read gives, and the site stays open. They are read only when every value
the package itself put into the array is known and the package never writes
it under an unfolded key; otherwise the array may hold anything and the read
names no candidate.

### When an open site is still exact

The claim "this call reaches this function unless outside code writes the
field" needs the unknown value at the site to have that one explanation. Three
things keep it honest:

- **Where the unknown value came from.** The describe solve records every
  place it adds an unknown value for another reason: a parameter outside code
  fills, an import nothing links, the result of unknown code, a field of an
  unknown object, a prototype chain too tangled to walk. Whatever such a place
  reaches is open in the plain way (`outside_value`). A variable whose unknown
  value none of them reaches is projected as a read of a field of an escaped
  object, so the solve sees `escaped_object` alone.
- **Writes of the package the rows cannot name.** Where the package writes an
  object under a computed key, from a source of unknown shape, through an
  accessor, a decorator or `eval`, the lowering marks the object as rewritten.
  A read from it, or from an object that inherits or was copied from it, is
  open in the plain way.
- **Stores through an open base.** `x.f = v` where `x` may be an alias from
  outside may write field `f` of any object. The solve opens every slot of
  `f` with a mark beside the kind, and a set that carries the mark claims
  nothing exact.

What the assumption covers and the stitch checks: another package of the
program storing into the field (a second target after the stitch, so the
claim is gone), and code outside every analysed package doing so. What the
package itself cannot rule out, and so assumes: outside code handing the
object to a function of the package that stores under a computed key
(`function set(o, k, v) { o[k] = v }`). That is outside code writing the
field through the package's own function; the stitch cannot see which key it
passes.

A member of a class the rows cannot read by name (an accessor, or a method
under a computed key that is not a literal) is kept on the class under a field
no read names, so `this` in it is an instance like in any other method.
`Object.assign(target, source)` with a source whose fields the rows do not
know lets both objects escape and links the target to the source: a read of a
field of the target is also answered from the source. The link is not the
prototype link, so `super` and prototype lookups do not follow it.

## Assumptions

| Id | Scope | Meaning |
|----|-------|---------|
| `sealed_bindings` | package-internal | No `eval` reference and no `with` statement, so every write of a binding is seen. |
| `within_budget` | package-internal | The solve reached a fixed point with no budget event. |
| `no_inward_flow` | boundary | No value from outside the package reaches the callee expression. |
| `prototype_closed` | boundary | No code outside writes a prototype the receiver inherits through. Recorded when the callee came through a field. |
| `no_outside_field_write` | boundary | No other package stores into a field the callee was read through. Recorded when the callee came through a field. |

A boundary assumption can be broken by a package the graph is stitched with,
so stitching re-checks it; a package-internal one holds whatever the package
is stitched with.

The list also names `single_literal`, `declaration_only`, `unique_reference`,
`declared_target`, `export_link` and `export_not_rewritten`. The solve does not
record them on its edges: its exact claim rests on closed sets rather than on
how a binding was declared or imported, and the direct tier that does rely on
them does not record assumptions yet. The type step claims nothing exact, so
no edge carries `declared_target`.

## Limits

- The claim is per site, not per calling context.
- Go solver edges are never exact; they keep the set's precision.
