# Call Graph

`CallGraph<'_>` is a preview SDK view over resolved call edges between
functions. Requesting it derives the `call_graph` capability.

It serves the best call edges the engine has. Every analysis stage adds to the
same graph: calls resolved from names, imports and declarations; Go's typed
frontend; value-flow analysis of the functions that reach a call through
variables, parameters, returns, object properties and imports; function
summaries; the declared types of receivers; and package models. There is one
call graph, and each edge says how far it can be trusted (see
[Tiers](#tiers)), so a rule chooses what it walks.

Use it when a policy is about the graph itself: what a handler calls, who calls
a gate, whether one function reaches another within a depth bound, and the
paths between them. Functions are the `FunctionId`s of the `Functions<'_>`
view, so a rule finds its roots and targets there and asks the graph about
them. For reachability policies written as event patterns, `Calls<'_>`
([calls.md](calls.md)) remains the query-object view.

## Example

```rust
use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/handlers-reach-admin-gate",
    description = "Every handler must reach the admin gate.",
    severity = "error"
)]
fn handlers_reach_admin_gate(
    ctx: &mut RuleCtx<'_>,
    functions: Functions<'_>,
    graph: CallGraph<'_>,
) -> RuleResult {
    let Some(gate) = functions.iter().find(|function| function.name == "requireAdmin") else {
        return Ok(());
    };
    let walk = CallGraphWalk::new(8).with_min_precision(CallEdgePrecision::SetupAware);
    for handler in functions.iter().filter(|function| function.name.starts_with("Handle")) {
        if graph.reachable(handler.id, walk).contains(gate.id) {
            continue;
        }
        ctx.report(Diagnostic::error(
            ctx.rule_id(),
            ctx.file_path(handler.file),
            handler.span.diagnostic_range(),
            format!("{} does not reach requireAdmin", handler.name),
        ));
    }
    Ok(())
}
```

## Query methods

| Method | Meaning |
|--------|---------|
| `callees(caller)` | Every edge out of `caller`. |
| `callers(callee)` | Every edge into `callee` (a function in the scanned sources). |
| `edges()` | Every edge. |
| `engine_edges()` | Every edge the engine finds by itself, without [corrections](../CORRECTIONS.md). |
| `reachable(root, walk)` | The functions and external callees reachable from `root`, breadth first, as a `CallGraphReach`. |
| `paths(from, to, walk, max_paths)` | Up to `max_paths` acyclic paths from `from` to `to`, each a list of edges. |

`CallGraphWalk::new(max_depth)` bounds a walk to `max_depth` edges;
`with_min_precision(minimum)` restricts it to edges at least that precise.
`CallGraphReach` answers `contains(function)`, `functions()`,
`externals()` (the labels of the external callees reached), and
`path_to(function)`, one shortest path as the edges it takes.

Every method returns its results in a deterministic order: the same sources
and configuration give the same answers on every run and at every job count.

## Edges

A `CallGraphEdge` is one resolved candidate callee of one call site:

- `caller`: the calling function;
- `callee`: `Function(FunctionId)` for a function in the scanned sources,
  `Symbol(SymbolId)` when a symbol but no function fact backs the callee, or
  `External(label)` for anything else;
- `file` and `span`: the call expression;
- `precision` and `algorithm`: how certain the edge is and how it was resolved;
- `correction`: the corrections file the edge comes from, if it is from one.

For each site and candidate, the view keeps the strongest claim for direct
invocation and the strongest claim for scheduled work separately. For
example, `useEffect(useEffect, [])` has two edges to the same label,
one for the import (`Syntactic`) and one for the callback (`Model`).

Unresolved call sites are not edges, and neither is an answer that names a
candidate without claiming it (rejected, unreachable, or missing setup). Open
sites stay visible: `polint unknowns --cap calls` lists them, and
`ctx.completeness()` reports them. A site can have edges and still be open,
when an analysis found some callees but could not show they are all of them.
Type conversions written like calls (`Kind(raw)`) are not edges either.

External labels name what has no function of its own in the scanned sources:
`go:func:fmt.Println` or `go:func:(*net/http.Client).Do` for a dependency's
function or method, `go:builtin:panic` for a builtin, `go:func:example.com/app.Run$1`
for a function literal, and the abstract callee a type-hierarchy edge names
(`go:interface-method:...`, `go:func-value:...`).

A function literal is part of the function that declares it: the calls written
inside a literal are edges of that function. A call *of* a literal (a helper
invoking the callback it was given) is an edge to the literal's label, so a walk
does not continue from it into the declaring function's other calls.

### Corrections

A repository can correct the call graph of its installed packages with recorded
runs and reviews, see [corrections](../CORRECTIONS.md). An edge a correction adds
has the algorithm `Recorded` or `Reviewed` and is always `Conservative`. An edge
a correction rejects is in `engine_edges()` only. The call stays open either way.
Every method but `engine_edges()` gives the corrected graph.

### Tiers

Every edge belongs to one tier, read from its precision:

| Tier | Precision | What the edge claims |
|------|-----------|----------------------|
| Exact | `Exact`, `SetupAware` | The call reaches this callee. |
| Conservative | `Conservative` | The call may reach this callee; it is one of the candidates an analysis could not narrow. |
| Heuristic | `Heuristic` | A guess from names, apart from the other two. It claims nothing. |

| Precision | Meaning |
|-----------|---------|
| `Exact` | The callee is fixed by the program text and its types, or by a value-flow answer with a single function. |
| `SetupAware` | A complete answer for the analyzed configuration (build tags, loaded packages, resolved imports). |
| `Conservative` | One of the candidates of an analysis that could not narrow them, or the one answer of a site the engine marks ambiguous. |
| `Heuristic` | Resolved from names rather than types or value flow. |

An answer the engine marks ambiguous is never served as exact: the view
reports it as `Conservative` whatever its analysis claimed.

A callee that may also be a value that is no function (an object the
package made, a module's `exports` object) throws on that path and reaches
nothing there. Such a value does not keep the functions the callee holds
from being claimed: `(0, _a.default)()` after Babel's interop helper, whose
other branch reads `default` from `{ default: obj }`, is exact when module
`a` exports one function there.

An exact target does not establish that the call executes. TypeScript
value flow can include assignments later in the function. For example,
`let f; f?.(); f = run` can show an exact target of `run` even though
the optional call skips invocation. Use control flow to check ordering.

A field that nothing stores on a function the package keeps to itself, and
that is no member of the built-in `Function.prototype` or `Object.prototype`
(`call`, `bind`, `name`, `toString`, …), is absent and reads `undefined`. This
rests on code outside the package not adding to the built-in prototypes, as
the `PrototypeClosed` assumption states. A function outside code can write,
or one the package writes under a key it cannot name, is read as before.

The JavaScript analysis treats top-level declarations as file-scoped,
as in CommonJS and ES modules. A classic browser script can instead
share bindings with other scripts through the global object. Overwriting
a global function that way can leave an incorrect exact edge.

An exact edge says which callee the call reaches. It does not say the answer
is complete: whether the call may also reach something else is the call
site's own state (`polint unknowns` lists the open sites). One kind of exact
edge sits at an open site by design. In TypeScript and JavaScript, when a call
reads its callee from a field of an object that code outside the package also
holds, and the package stores one function in that field, the edge to that
function is `Exact` under the assumption that outside code does not write the
field. This includes passing the object to an unresolved global function.
The site stays open with the reason `Inflow(EscapedObject)`. The claim
is made per package and checked again when package graphs are stitched: a
package in the program that writes the field makes the edge `Conservative`.
It is not made when the package itself may write the field in a way the
analysis cannot name (a computed key, `Object.assign` from an unknown source,
a store through a value from outside), or when a value reaches the callee in
any other way.

`CallEdgePrecision::at_least(minimum)` compares precisions; `Exact` is the
highest. A walk with `with_min_precision(CallEdgePrecision::SetupAware)` stays
in the exact tier; `with_min_precision(CallEdgePrecision::Conservative)` adds
the conservative tier; a walk with no minimum also follows heuristic edges.

| Algorithm | Edges |
|-----------|-------|
| `Static` | Go static calls: functions, methods on concrete receivers. `Exact`. |
| `VariableTypeAnalysis` | Go interface-method and function-value calls, to every concrete type or function literal that flows to the call. `SetupAware`. |
| `ClassHierarchy` | Go dynamic calls variable-type analysis gives no callee for (typically an interface parameter of a function nothing in the program calls): every implementation in the program. `Conservative`. |
| `TypeHierarchy` | Go dynamic calls whose class-hierarchy answer lists more than 16 candidates, or that neither analysis resolves: one edge to the abstract callee. `Conservative`. |
| `Syntactic` | Calls resolved from names, imports and declarations: TypeScript and JavaScript calls, and Go calls in files the typed frontend did not load. `SetupAware` when a resolved symbol backs the callee, `Heuristic` when only the name does. A named package boundary is `Conservative`. Imports followed to declarations in the analysed files can also have `PointsTo` targets. |
| `PointsTo` | TypeScript and JavaScript calls of a function value: a callback, a parameter, a variable, a returned function, an object property or an imported binding. `Exact` when one function reaches the call, `Conservative` when several do. |
| `Summary` | Calls whose callee a function summary confirms. The edge claims no more than the summary or the call's own answer. TypeScript and JavaScript calls have no such edge: their targets come from the other algorithms, and are the same whichever other views a rule asks for. |
| `Model` | Calls a framework model or a repository model declares, for behaviour the code alone does not show (a framework invoking a handler). A model answer the engine cannot narrow is `Conservative`. |

`TypeHierarchy` edges also come from the TypeScript type checker when the type
sidecar is on: a call whose receiver's declared type names the method. They are
`Conservative` when the receiver may hold another implementation.

## Go setup and limits

Go edges come from the typed Go frontend, which loads each module with the Go
toolchain from its nearest `go.mod` (or the `[languages.go]` `module_roots`);
see [the consumer setup guide](../CONSUMER-SETUP.md). Its answers have these
limits:

- Variable-type and class-hierarchy answers are over-approximations of the
  program as loaded, except for calls made through reflection or `unsafe`.
  Neither distinguishes calling contexts: a helper that calls the function
  value it was given has an edge to every function or method value any caller
  passes it.
- Dependencies are loaded from export data, so a callee whose concrete type
  exists only inside a dependency's code is not a candidate.
- `_test.go` files are type-checked only when `[languages.go] include_tests`
  is `true`; calls in Go files the frontend did not load (and every Go call when
  no module root covers the files) resolve from names, with `Syntactic`
  algorithm and at most `SetupAware` precision.
- Calls into code reached through a framework (a router invoking a handler)
  are not call edges of the caller unless a model declares them (`Model`).
- A dynamic call lists at most `[solver.go] max_candidates_per_callsite`
  candidates (default 128). A call with more keeps the first ones in label
  order and records a `budget_exceeded` unknown for the rest, so the calls
  analysis reports itself incomplete.

`ctx.completeness().status_for("call_graph")` reports whether the run
finished, hit a budget, or left unknown call sites.

## Package calls in TypeScript and JavaScript

A rule can match `CallGraphCallee::External("react#useEffect")` even in a
checkout without `node_modules`. A bare module specifier and the exported
name form the label. For example, `import { run as start } from "@scope/pkg/tools"`
followed by `start()` gives `@scope/pkg/tools#run`. A default import or a
direct call of a CommonJS export uses `#default`. A method on a default import keeps that segment, as in
`axios#default.get`. Namespace and CommonJS members use the property name
directly, as in `react#useEffect`. The CommonJS property named `default`
uses `pkg#default.default` to distinguish `require("pkg").default()`
from `require("pkg")()`. Generic exports support one additional member
step. For example, `require("axios").default.get(url)` gives
`axios#default.default.get`. A dot inside a quoted export or property
name is escaped as `%2E`, so the single export `"default.get"` gives
`pkg#default%2Eget`. Export and property names must be nonempty and contain
only letters, numbers, `_`, `-`, `$` or single dots. Names with spaces,
percent signs or consecutive dots do not receive package labels.
The engine follows aliases and statically
named properties through the value flows it can see. Relative files resolved within the
analysis retain their local targets. A named default function or class
declaration exports a live binding. If the defining module reassigns it,
an imported call can have both the original and the replacement as candidates.
This also applies to visible writes to named properties of imported objects
and modeled clients. After `client.auth.getUser = local`, a call can reach
both `local` and the package method conservatively. Clients from separate
factory call sites are tracked separately. Repeated calls at one site can
share candidates. Unmodeled return values and writes through unknown keys
can still lose the local target.

These edges have `Conservative` precision and the `Syntactic` algorithm.
The named external edge replaces the local import symbol at that site.
Walks that require `SetupAware` or higher skip it. URL schemes such as
`node:fs` fall outside bare package matching.

The labels identify a binding at the package boundary. The package can be absent,
its exports can vary by version or runtime, and an unresolved bare path
alias may look like a package. A call can remain open and have other targets.
A path resolved to a local file keeps that identity even if the file
contains syntax the value analysis cannot lower. Such imports remain open
without acquiring framework models from the spelling of the path.
In this case a direct re-export can retain a syntactic target while an
intermediate module that re-exports a local constant alias can lose it.
The graph does not traverse dependencies or verify their implementations.
When the enabled rules request call facts, policies can match a direct
import by its local binding (`start`) or its external label
(`@scope/pkg/tools#run`). An `Events` rule can see package labels if another
enabled rule requests `CallGraph`. Request both views to ensure that the
labels are available when the rule runs alone.

Labels alone do not uniquely identify the origin. Both global `fetch` and
an import of `fetch` from a package named `platform` can produce
`platform#fetch`. When both reach the same call, the graph can keep a
single edge with the `Model` algorithm. A package export and a modeled
factory result can also share a label.

Built-in models add `Conservative` edges with the `Model` algorithm.
A single site can have both the import edge and edges to scheduled functions.
For example, if `load` comes from `actions`, then `useEffect(load, [])` has
a `Syntactic` edge to `react#useEffect` and a `Model` edge to `actions#load`.
A JSX tag naming an imported component identifies the package binding
directly (`Syntactic`). A local component or an event handler uses `Model`.
Both kinds of JSX edges describe possible work by the renderer.
Literal `require` and dynamic imports inside JSX handlers use the same
module resolution as other calls. A local file selected by a path mapping
takes precedence over a package model with the same name.
Explicit type-only re-exports (`export type` and `export {type X}`) do
not select runtime models or shadow runtime exports from another module.
Without type information, a plain `export {X}` can still hide a runtime
star export when TypeScript erases `X`.

For classic JSX, a local `React.createElement` or a `@jsx` comment
naming a local factory (such as `/** @jsx ui.make */`) can add a conservative
`Model` edge at the opening tag or fragment. The factory receives the tag,
props and children. A fragment uses `React.Fragment` or the name in a
`@jsxFrag` comment. The graph keeps the result open because the build can
use a different transform. It does not infer a custom factory from build
configuration alone.

Classic transforms differ in how they recognize JSX directives. The graph
keeps the default factory and named alternatives from line and block
comments anywhere in the file. Babel can use a directive after an import
or after the JSX itself. TypeScript reads leading comments only.
A factory such as `this.make` uses the enclosing receiver. Lookup skips
type-only names. A default parameter can use an outer factory even if
the function body declares a local factory with the same name.
TypeScript can erase a `const enum` that shadows a factory or fragment
name. The graph keeps both bindings because the build can also preserve
the enum. An ordinary enum or local variable still shadows the outer name.
For namespace declarations alone, lookup conservatively keeps an outer
candidate because the namespace may contain only erased declarations.

Ordinary indentation between lines is ignored and a space on the same
line is a text child. Unicode whitespace and character references can
shift arguments. For example, Babel decodes `&#10;` before trimming and
can drop that child, while TypeScript keeps a newline argument. The graph
allows later children to reach either parameter. When several children can
disappear independently, it combines the remaining argument positions,
which can add extra conservative targets.

A path mapping for `react` can select an application implementation of
`createElement`. Its body can reach callbacks passed as children. The
external React runtime is represented by component and event edges.

A factory can replace `C.run` on `<C/>`, copy a prop into a captured object,
or call a prop with a value from the enclosing scope. Inherited properties,
shallow copies and callback results can also expose mutable values. Later
calls through those inputs can lose exact precision even with a read-only
factory. A getter on a tag, factory or spread can change a property before
the next prop expression runs, so a guard on that property can become
unknown.

| Model | What a rule can see |
|---|---|
| `@oaiz/sdk` | `createClient` results carry a client identity. Calls to `from`, `rpc`, `auth.signIn`, `auth.signOut`, `auth.getUser`, `auth.getSession`, `auth.onSignOut` and `events.publish` use labels such as `@oaiz/sdk#client.auth.getUser`. Availability depends on the client overload. The steps of a query and the other methods are not named here; [`flows`](data-flow.md#how-typescript-and-javascript-are-analysed) names them. |
| React | `useEffect` and `useMemo` can reach their first argument. `useCallback` returns its first argument without invoking or scheduling it, so invocation edges appear at consumers of the returned function. JSX opening tags can reach components and event props such as `onClick`. |
| `@tanstack/react-query` | Query hooks, including suspense and infinite variants, can reach `queryFn` on the options object. `useMutation` can reach `mutationFn`. |
| React Router | Browser, hash and memory router factories and `useRoutes` follow route arrays and nested `children` to `loader` and `Component`. JSX `Route` props can also reach those functions. A route's `element={<Page/>}` reaches `Page` at its JSX tag. |
| Timers and microtasks | `setTimeout`, `setInterval`, `setImmediate`, `process.nextTick`, `queueMicrotask` and promise handlers can reach scheduled functions. The registering call cannot establish execution order inside a callback. |
| Web platform | An unshadowed global `fetch` gives `External("platform#fetch")`. A parameter called `fetch` or an arbitrary object's `fetch` method does not select this model. |

Scheduling means the function may run later. React's `useCallback` returns
a memoized function without invoking or scheduling it, so memoizing a function
does not emit a callback edge at the `useCallback` call site; an edge to the
original target appears where a consumer calls or schedules the returned value.
No execution order, render, event delivery or route match is guaranteed. JSX
event prop names start with
`on` followed by an ASCII uppercase letter, including on custom components.
Computed keys, opaque spreads, wrapper functions and callbacks whose values
are unavailable can leave targets unknown. A hook or SDK factory forwarded
through `call` or `apply` can lose its model. Synchronous invocations such
as `items.map(importedFn)` can retain the package label. If the function
also overrides `map`, both roles can reach the same target. Binding a
hook can supply its callback before the hook runs. For example,
`useCallback.bind(null, visit)` returns a hook whose result can reach
`visit`, even when the later call passes only a dependency array.
For `Function.prototype.call.bind(useCallback)`, the first argument
supplies the receiver and the second supplies the callback. A bound
`apply` reads the callback from the first element of its argument list.
If the list can change, other elements can also appear as candidates.
A wrapper such as `visit.call.bind(visit, null, 0)` can reach `visit`
when passed to a JSX event, timer, array method or hook. When a hook
returns its callback, the graph follows the original argument through
the bind, including across modules. A heuristic spread candidate stays
heuristic at a later call through that result.
Passing query options directly can preserve a callback that spreading
the same imported object loses. An alias of a timer or a qualified
access such as `window.setTimeout` can miss the scheduling model.
Promise handlers are recognized by method name. An unrelated `then`,
`catch` or `finally` method can add a conservative callback candidate,
including on the result of a locally defined `Promise.resolve`.
For a recognized timer, a stored spread can supply both the delay and
callback arguments. Binding its elements to possible parameter positions
is heuristic, as with other calls through a spread.
The models add call edges only.
See [Data flow](data-flow.md) for what a flow query can answer.

### Stored package graphs for installed dependencies

When you want `CallGraph<'_>` to follow installed TS/JS dependencies under
`node_modules/` and reuse each package's extracted graph across checks, opt in
under `[languages.ts]` in `.polint.toml`:

```toml
[languages.ts]
package_graphs = true
entries = ["src/main.ts"]
loader = "node"
```

- Every edge served through `CallGraph<'_>` still comes from the same stitched
  solve and carries the same `Exact`, `SetupAware`, `Conservative`, or
  `Heuristic` precision tier as whole-program analysis over the same selected
  files. Cross-package writes invalidate single-package `ExactOpen` assumptions
  at stitch time.
- Reachable dependency files enter the same analysis database, so `Functions<'_>`
  and `SourceFiles<'_>` resolve real dependency targets. Narrow a rule's `files`
  list (for example `files = ["src/**"]`) when you only want to report at
  application callers.
- Loose files directly under `node_modules/` (not inside a package directory)
  and workspace-excluded files are skipped before traversal and reported via
  `polint/scope`.
- When a rule of the same check asks for flows (`DataFlow<'_>`) and a selected file
  imports React, React Router or `@oaiz/sdk`, the files are analysed as one program and
  no stored graph is read: it does not have the names of library calls flows need. The
  edges are the same.
- `package_graphs` also takes a list of package names, `["@tanstack/react-query"]`. Only
  these and what they need are read, and the stored graphs also serve a check with flows.
  When a rule asks for flows, an object made from a class of another package keeps its
  methods, and what `useState`, `useMemo` and `useSyncExternalStore` give back is known, so
  the graph then has more edges from one package into another. Each has its tier, and none
  gets `Exact` by it. See [Packages](data-flow.md#packages).
- Stored graphs live in the private per-user platform cache directory (or
  `$POLINT_CACHE_DIR/package-graphs/v1`) and are verified on every read; see
  [the consumer setup guide](../CONSUMER-SETUP.md) for cache trust, override,
  and removal details.

## TypeScript and JavaScript call sites

Every call written in a TS/JS function is a call site of that function,
including calls in parameter defaults (`function f(x = g())`), destructuring
defaults and computed keys (`const { a = g() } = o`), and the operands of
unary and binary expressions (`!function () { ... }()`). A call through a
comma sequence, `(0, m.f)(x)` as compilers emit for imports, is a call of its
last operand, `m.f`, run with `this` undefined.

Computed class keys and decorators evaluate `super` against the enclosing
method. A member body uses the class it belongs to. Functions passed to a
decorator or created in a computed key own the calls inside those functions.
Legacy TypeScript can emit a decorator expression and its computed key on
an abstract or declared field even when the field itself disappears. Those
expressions can mutate their inputs. A guard inside them cannot establish
coverage for a later call because another transform can omit them.

A class decorator can replace the constructor. A call such as `new Alias()`
can therefore list the original decorated class as a conservative candidate
even when it is the only known target. The site stays open through aliases
and imports. The graph does not infer which constructor a decorator returns.

A class or constructor function that code outside the analysed files can
reach (an export, or a value passed to code the analysis does not see) is
also constructed there. `PointsTo` reads such an instance where the outside
code may hand it in:

- `this` of an escaped method holds the instances whose prototype chain
  reaches the object the method is stored on, so `this.m()` in a class method
  or in `F.prototype.g = function () { ... }` has the `m` of that class and
  of every subclass in the analysed files as candidates;
- `this` of the constructor holds its instance, so a function the constructor
  stores on `this` is a candidate wherever the field is read;
- a field read from a value outside code passes in (a parameter of an
  exported function, say) is also read from every such instance: `cmd.name()`
  lists the `name` method of each class outside code can construct that has
  or inherits one. When the function calls methods on the parameter
  unconditionally (in the straight-line statements that open its body, not
  under `&&`, `||`, `??`, `?:`, an optional chain or a nested function), only
  the instances whose class has or inherits every one of those methods are
  read: `option.name(); option.attributeName();` lists the `name` of the
  classes that also have `attributeName`. Any other value would make one of
  those calls throw. When no class meets them, the value is none of the
  package's instances, and the read lists every class with the method, as
  without the calls.

These edges are `Conservative`, and the site stays open with the inflow that
reached it (`InwardThis`, `InwardParameter`, `EscapedObject`): outside code may
pass any other value, and may construct a subclass of its own. The candidates
are answers at the call site only: a method read from such an instance and
passed on as a value is not followed further, and a call through `super` is
not answered this way. A class nothing outside reaches is answered from the
instances the analysed code creates, as before.

A spread or `.apply` can pass the elements of a fresh array literal by
position. A spread can also preserve the positions of a dense array
literal assigned to a non-exported `const` whose only reference is the spread.
An importer can change an exported array without adding a reference in the
declaring file. A possible replacement of the inherited iterator or its
`next` method can also disable positional binding across files. Destructuring,
`for…of`, spreads and `Array.from` can pick up generator yields and values
returned by replacement `next` methods. An iterator method can also return a
built-in iterator such as `items.values()`. The ordinary elements remain
possible. When a named iterator method mutates `this`, the mutation can
invalidate later indexed reads on the object being iterated.
This includes consumption by `Promise.race` or `Promise.any` and patterns
such as `const [,] = items` that skip the yielded value.
A copy of known named data such as `Object.assign(Array.prototype,{tag:1})`
leaves spread positions intact. Symbol keys share a slot, so an unrelated
symbol can introduce extra candidates. A local constant can name the symbol.
A write through an unknown key can invalidate positions without identifying
the iterator method. The graph can miss the values it yields.
With other stored arrays, an alias can change the slots before the call.
The solver follows possible element values through the heap, so
multiple candidates may reach a parameter. A hook called with a leading
spread can register any possible first argument, including a later argument
when the spread is empty. A call such as `reverse()`, `splice()` or `fill()`
can change the target of an indexed read through an alias. Writing to
`length` can also let a later `push()` replace a known slot. The graph keeps
these reads open even when the new position is unknown. Recognized array
mutators can also invalidate an indexed target when destructured, bound
or invoked with an explicit receiver, including via `Reflect.apply`.
This includes methods extracted from the `value` of an
`Object.getOwnPropertyDescriptor` or `Reflect.getOwnPropertyDescriptor` result.
For `Object.getOwnPropertyDescriptors`, the analysis groups the map's
entries together. A method taken from one entry can therefore have the
mutation effects of another, even after copying or enumerating the map.
Reading `get` or `set` on a descriptor can retrieve an accessor. Calling it
can return a writer such as `Reflect.set` or an array mutator. The analysis
considers the source object's possible accessors together, so even a
different key can weaken a call. When a computed read supplies the
descriptor or selects its accessor, the analysis tracks possible writes
through the receiver, argument and return value. The accessor itself can
remain unnamed at that call. The legacy `__lookupGetter__` and
`__lookupSetter__` methods can also retrieve inherited accessors.
For an extracted `Reflect.set`, the fourth argument can supply the receiver.
A local alias of `Reflect.apply` can forward an accessor call and its result.
When `call` or `apply` forwards a writer through a stored argument list,
the solver considers possible destinations among the elements of the
list and its nested argument list.
At `handlers[key]()`, reordering the array, defining a named property
such as `tag` with `Object.defineProperties`, setting a symbol property or
changing the iterator preserves known candidates from numeric slots.
When the receiver may be several arrays, each can contribute candidates
independently. After an assignment such as `handlers[i] = high`, the call
`handlers[key]()` can retain both `high` and the original elements.
A fixed read such as `handlers[0]()` can still miss `high`. An array
with an unknown element can still contribute its known callbacks.
An indexed read of a rest parameter can also reach the supplied
callbacks without proving which one occupies the index. The call remains open.
Arbitrary wrappers can hide the mutation or replacement value. A custom
iterator can yield values outside the known elements, including during
destructuring. A consumer can mutate a yielded object even if the program
never calls `next` explicitly. The analysis allows that mutation on every
yield, including when a particular consumer only reads the value.
For an explicit `rows[Symbol.iterator]().next().value`, the graph follows
possible elements and key-value pairs. Arrays and sets yield elements,
while maps yield pairs. Without a receiver type the graph allows both.
A local iterator method can still contribute its own return value.
Assigning an array method such as `values` or `map` can leave the inherited
method in place. The graph keeps this possibility even for an unconditional
assignment because it combines writes across paths. A modeled method such
as `map` can still reach its callback through a rest parameter, a property
read or a call result. An object literal with its own `map` method can
suppress the array model. An uncertain receiver can add a callback even
if the actual receiver is an unrelated object. A stored override can also
forward calls through `Reflect.apply` or a bound function. The graph can
follow a bound function through properties, parameters and returns.
The target can be known even when its argument positions are uncertain.
A direct call of a bound function received through a spread retains
the spread's heuristic tier. A hook that returns the same function can
preserve that tier too. Separate model edges through `call`, `Reflect.apply`
or array callbacks can still report conservative candidates.
For a package callback passed through bound forwarders, the model can
skip two receivers and read up to two nested argument lists. Deeper
wrappers can leave the callback unidentified. An indexed or computed getter on
an argument list can supply a callback, including through a prototype.
A computed property in the argument list passed through bound `apply` can
supply the callback returned by `useCallback`. This includes a getter
installed by `Object.defineProperties`. A computed lookup on an ordinary
object, such as `useCallback(fns[k], [])`, can also carry conservative
candidates when the returned callback reaches a call site.
Borrowed array methods such as `Array.prototype.shift.call(args)` can
move a later argument to the first position even on a plain object. The
model can retain both positions, including a value supplied by an
inherited getter.
An append after a length change can replace the first argument.
On a plain object with a missing or zero `length`, even the first
borrowed `push` can overwrite an existing property at index zero.
The graph can include the inserted value at other indices as well.
Borrowed `push`, `unshift` and `splice` can also create numeric properties
on a Map or Set. A shallow copy can carry these properties through an
intermediate object without copying the collection's entries. If a
property holds an array, reversing it through the copy can change
the target of a later call through the original array.
For `Array.from`, indexed getters and computed properties can supply
callbacks or expose objects to mutation. This includes data and getters from
numeric or computed entries in the descriptor map passed to
`Object.defineProperties` or `Object.create`. An indexed read or array
destructuring can also see a descriptor installed by an alias of
`Object.defineProperties`. A constant alias of `Object.defineProperty`
can retain a known property name. Passing the installer through
`Reflect.apply` can still lose the key and its target. A computed field
on the descriptor can supply either the value or the getter. An accessor
on the descriptor can itself return a getter with bound arguments.
Installing the getter alone does not pass those arguments to it.
When a read is possible, the graph records a conservative callback at
the descriptor installation.
A bare property read has no call site of its own. This edge can expose
the getter to a reachability query, but does not establish when it ran.
An indexed read of a copied array can also pick up a replacement from
a helper's descriptor, an inherited `value`, or an own property copied
with `Object.getOwnPropertyDescriptors`. When the destination key is
unknown, a read can include the replacement alongside the original value.

Object spread, rest and `Object.assign` can read getters on the source even if the program
discards the copy. `JSON.stringify` can also read nested objects and
look up an inherited `toJSON` getter installed by a property descriptor
before enumerating own properties. If that getter returns a function,
the model can call it with the object passed to `JSON.stringify` as
`this`. The graph can miss calls to methods on nested objects.
A computed descriptor key can represent `toJSON` even when the code
uses another key at runtime.
An unresolved call or an export can expose getters to outside code.
The graph can include extra callbacks when it cannot distinguish keys,
enumerability or the properties that outside code reads.
When a computed key, an argument list or a chain of accessors has
several possible receivers, the analysis can miss a callback or a write
through one of those receivers. Wrapping a parameter as `x = [x]` alone
does not establish which elements a later `x[k]` can return.
A named descriptor such as `label` alone does not supply an element.
A computed read of a local array can carry a
callback or a receiver for a later write through the array. Possible
values include the original elements, computed writes and named properties.
Both `a[k](token)` and `const f = a[k]; f(token)` can reach those callbacks.
Only the first form passes `a` as the receiver. When a local value
can be an array literal or a plain object, either form can also select
the object's members, including callbacks with bound arguments. For
example, if `a` can be `[visit]` or `{open: visit.bind(null, 0)}`,
the argument reaching `visit` can be `token` or `0`.
The graph can miss saved callbacks when the array comes only from a
parameter or a factory. It can also include extra candidates when a
branch has already ruled out an object. For a saved callback, a preceding
`if (!Array.isArray(a))` can exclude nonarrays when the branch exits or
replaces `a` with an array literal. This assumes the built-in check and
requires a binding without redeclarations whose assignments all use array
literals. An instance with a prototype can remain a candidate because
its constructor may be an Array subclass.

A dynamic key can also select a function from an object used as a table, as in
`handlers[name](event)`, `const f = handlers[name]; f(event)`,
`rules[group][i](value)` or a value from `Object.entries(handlers)`. The own
properties the package gives the object by name, and the elements of an array,
are `Conservative` candidates and the site stays open. Inherited members are
not candidates, so `this[name]()` does not list the methods of the class. A
read from an unknown value that may also be one of several objects names none
of them.

These functions of a table are not listed:

- a member under a symbol key;
- the result of a getter, when another package exports the table;
- members spread in from another package's table, as in `{ ...base, own }`;
- the targets of `.call` and `.apply` on a function read from another package's
  table.

When a function read this way receives a list of unknown length, as in
`handlers[name](...args)` or `f.apply(null, args)`, the graph names the function
but does not pass it values from the list or follow its result. Conditions are
not followed either: a test such as `if (isGetter(f))` does not narrow the
candidates on either side.

Repeated reads of `arguments` in a function and its nested arrows refer
to the same object. In non-strict functions with simple parameters, a write to
`arguments[0]` can replace the first parameter. This includes writes
through helpers and borrowed array methods such as `reverse`. Assigning
to the parameter can also change the result of reading `arguments[0]`.
A default parameter or a strict function disables this aliasing. Positional
reads such as `arguments[1]` beyond declared formals preserve their argument
position within a bounded prefix before merging further actuals into the
function's rest union, and forwarding `arguments` through `apply` supplies
those conservative candidates to the target. The graph can still retain an
earlier value after an unmodeled write.
A saved callback can pass through several helpers even if only one
invokes it. When a single call can reach multiple functions, the graph
can still miss members of an alternative receiver.
Named and computed properties can reach the array through `Object.assign`
and spread copies. A read can also find a property on the array's prototype.
Iteration and `values()` can expose computed writes as possible elements
of an array literal or a result of `map`, `Array.from` or `Array.of`.
Fixed and computed reads of `toSorted`, `toReversed` and `slice` results
can reach the source elements as conservative candidates, including
callbacks written through computed keys before the copy. The graph
can include elements outside a slice. Copying leaves the source array's
positions intact.
The graph can miss a write to an array created with `new Array()` or a
computed write followed by a fixed-index read. On a Map or Set, assigning
a numeric property does not add a collection entry. Computed reads
and array-like argument lists can select that property independently
of the values returned by `values()`. When the same computed read
can select a collection property or an array element, a saved callback
can come from either one. A copy can overwrite an own index. It skips
inherited properties, but a prior `reverse` can move an inherited
value into an own index that the copy then reads.
The graph can include extra candidates
when the key or the length of the array-like object is uncertain.
This can weaken an indexed target even when the graph cannot identify
the function that took its place. When an ordinary `apply` loses its argument
positions, a getter with an unknown key can still contribute mutation
effects even though the graph can miss the value it returned.

When a bound local function passes through a hook or a property, the
solver can recover the arguments captured by each successive `bind`.
It keeps the first bound receiver even through a later `call`, `apply`
or `bind`. A constructor call uses the new instance instead. Each function receives its
own captured receiver. If both bound and unbound paths reach the same
function, their receivers can be combined.
Written arguments follow the full prefix, including literals. At a call
that can reach two different bound functions, each parameter can receive
captured values from either alternative. This can add spurious callbacks
and argument flows.
A spread of unknown length leaves positions uncertain from the spread
onward.
If a chain of bindings branches or cycles, the solver keeps the values
but can lose all positional precision. A captured callback can itself
call another bound function. The solver repeats parameter binding until
the argument sources stabilize. Each newly discovered nesting level
can cost another solve. When the same inputs keep changing, the solver
combines alternatives, which can add values from earlier passes.
Forwarded calls and platform callbacks also receive captured arguments.
An alternative built-in or package call keeps its own argument mapping.
Both `f.call.bind(f)` and
`Function.prototype.bind.call(f, null, x)` can produce a wrapper that
reaches `f`. The graph can still miss a callback
passed to a helper-installed wrapper around `Array.prototype.map` even
when it can track a mutation through the same kind of wrapper.

Changing an array's prototype through `Object.setPrototypeOf`
or `Reflect.setPrototypeOf` can replace that iterator without writing any
numeric slot. A literal string or integer key in `Reflect.set` supplies a
possible write. Conditional overrides of array mutators and aliases of
property writers such as `Object.assign` can leave a read open even if the
graph only knows the original target. A stored property writer follows
the graph's argument, return and property links, including modeled
collection values. This can rule out an exact claim without recovering
the replacement function. For example, a replacement iterator can open
a destructured call while the graph still lists only the original element.
An indexed read can also pick up a writer inserted by `push`, `unshift`,
`splice` or `concat` when the model cannot determine the insertion index.
The same applies to objects containing writers and imported callbacks.
These reads stay open because the element can occupy another position.
A stored spread before a property writer's destination can be empty, so
later arguments can also be possible destinations. The same uncertainty
applies to a callback receiver and to arguments forwarded by `call`,
`apply`, `bind` and `Reflect.apply`. For example, `a.fill.call(...xs, a, f)`
can replace the elements of `a` when `xs` is empty. A property descriptor
with an explicit prototype can inherit its value or getter.

A getter, a literal prototype or the value in an iterator entry can expose
a nested array to mutation. A method selected by a dynamic key can also
write through its arguments. The solver follows possible writes separately
from target selection. For example, binding the target and key of
`Reflect.set` still allows its caller to supply a different receiver.
A possible write can occur after a read or fail against a non-writable
property. A read on a rewritten object can therefore retain both the
candidate own property and an inherited method. This includes numeric
keys supplied to `Object.defineProperty` and `Reflect.defineProperty`.
An ordinary assignment in a branch, in a helper or after a read can
also leave the inherited method visible. For implicit methods such as
`Object.prototype.toString`, `Function.prototype.call` and
`Array.prototype.values`, the analysis keeps an unknown alternative
alongside a possible override. This includes receivers that inherit
from an array through `Object.create`. It can therefore weaken an assignment
even when the built-in cannot run, for example on a null-prototype object.
A direct method assignment
immediately after a plain object literal can establish an own method.
This also works for `Object.create` with a null prototype or a fresh
literal containing only named data properties. A frozen prototype or a
non-writable inherited property can cause assignment to fail silently
in non-strict code. In those cases the graph keeps inherited candidates.
An assignment to `__proto__` can change the prototype even immediately
after allocation. Reading `__proto__` can expose the prototype to mutation,
even when a data property of that name could shadow the inherited getter.
The legacy `__defineGetter__` and `__defineSetter__` methods can replace
an indexed property. Other assignments may retain extra inherited candidates.
Installing an accessor on `Object.prototype`, `Array.prototype` or
`Function.prototype` can intercept the first assignment to a fresh
object, array or function. The analysis groups possible receivers of
these implicit prototypes, so it can also weaken unrelated method
assignments in the same package. A call to
`Object.getPrototypeOf`, `Reflect.getPrototypeOf` or a read of
`__proto__` can expose the same prototype. An inherited getter runs with
the object being read as its receiver, even on a long prototype chain.
An inherited setter can mutate the assigned value or a field on the
receiver. The solver follows both inputs for possible mutations, including
an object returned by a callback supplied to the setter. A computed key
can make more than one setter relevant.
For example, writing a replacement method through `o.constructor.prototype`
can leave only the original method as a conservative candidate, even when
writing directly through the class prototype would include the replacement.
The same recall limit applies to writes through an unknown key or a forwarded
writer such as a bound `Object.assign`.

A computed read, including a destructuring read, or `Reflect.get` can
expose an array to a later mutation. A getter can read from the explicit
receiver of `Reflect.get`. A leading spread can shift the property key,
so that read may consider several fields. Array rest keeps possible
element aliases without assuming a fixed position. This can include
elements skipped by the pattern. `Object.values` and `Object.entries`
can also expose mutable objects through a shallow copy or an own getter.
This includes nested reads such as `Reflect.get(o, k).items.reverse()`.
An assignment through an unknown index or a change to `items.length`
can also replace a known element. A dynamic key can select a getter
that returns a nested property of the supplied receiver. Qualified
calls such as `globalThis.Object.entries(o)` and `window.Object.values(o)`
enumerate the argument when the global name is unshadowed.
The analysis follows the possible mutation through the `items` field
without treating every property of `o` as a target of the call.
This includes aliases stored under unknown keys or passed through several
computed reads. A computed method such as `a[k].call(a)` can also select
an array mutator, even when the runtime key names a read-only method.
A spread, rest binding or `Object.assign` can copy a computed own property,
including the value returned by a getter. This also applies to descriptor
maps passed to `Object.create` or `Object.defineProperties`. A prototype can
supply a computed property without making it part of such a copy. An
inherited getter can read fields on its receiver. The analysis considers
all known objects inheriting that getter, so a mutation through one
receiver can weaken calls on another. A mutator can also be passed
as the receiver to `Function.prototype.call` or `apply` through `Reflect.apply`.
Invoking `bind` through `call` or `Reflect.apply` can capture a mutator
receiver or part of a property writer's argument list. Binding `call` or
`apply` can capture a mutator before its receiver is available. A later
invocation can supply the array, even through a second binding.
A binding can also capture the full argument list, as in
`Reflect.apply.bind(null, Reflect.set, null, [a, 0, f])`. The graph
allows for the write even if the wrapper escapes before being called. In
`apply.bind(call)(reverse, [a])`, the receiver comes from the argument
list. The solver follows nested lists, including inherited elements,
computed numeric keys and getters on array-like objects. The argument
list itself can also come from a computed property or getter. A forwarded
`bind` can leave a writer's destination for a subsequent call. Once a list loses positional information, any of its elements
can contribute a possible receiver.

For descriptor maps returned by helpers, passed as parameters or
copied through object rest, the solver groups possible entries. An
accessor on a descriptor can itself supply the getter. A write
through one property can therefore affect the precision of other properties.
An array passed to unknown code can come back as the receiver of
`reverse`, `fill` or another method that changes existing positions.
This includes receivers read through globals, caught exceptions, generator
resumption values, `arguments` and computed properties of unknown objects.
A write through an unknown key on a call result can also replace a named
method of an input to that call. The analysis follows local copies and
property reads back to the call, then checks identifiable receivers,
arguments and their named fields. It can miss aliases when several
objects reach the same input or when one call saves an object and a
different call returns it through hidden state.

For `Object.fromEntries` with a literal list of pairs and known string keys,
the result can carry the original values as properties. A helper writing
through one of those properties can therefore invalidate a method on the
original instance. The result remains open because the iterator can change.
An unknown write can weaken indexed reads of any escaped array in the package,
even when the receiver at runtime is a different array. Appending with
`push` alone does not move existing elements. Reversing a fresh spread
copy keeps the original positions intact. A call to `slice()` can also
reach an unknown method that returns its receiver, so reversing its
result can weaken an indexed read of the original.
The writer itself can come from an inherited getter, an object rest
copy or a method extracted into a local variable. Following a possible
write can weaken an edge even when the new target remains unknown.
Deleting a property with `delete` or `Reflect.deleteProperty` can expose
an inherited method. A known key in a `delete` expression opens that field.
A dynamic key or `Reflect.deleteProperty` can also make reads of unrelated
properties on the same receiver conservative.

An object spread copies each known field source once per snapshot,
including preceding writes through local binding aliases. A function
can also spread a later `const` object literal with named data properties,
including through a local alias. Object rest and spreads of objects with
unknown fields can carry nested aliases. The graph leaves their reads open
and may include keys the copy excluded. When a spread and an explicit
property supply the same field, both targets can remain conservative
candidates regardless of order. An unrelated assignment on a loaded
object does not establish its complete shape. An alias can add a field
even to a literal. Spreads and rest copies can receive the result of an
own getter, including an array that a later call mutates. A write through a copied
alias can still leave the replacement target missing at an open site.
Later `let` initializers, getters, nested
spreads and writes through arbitrary function calls can still be missed.
An array hole can miss a target inherited from `Array.prototype`.

Arguments that no named parameter takes are kept in an array: a rest
parameter (`function (...args)`), `arguments`, and the arguments a spread
(`f(...args)`) or `fn.apply(thisArg, arguments)` hands on. A function read
from that array and called is a candidate of the call in the `Heuristic`
tier, at an open site: one array holds the trailing arguments of every
caller, so the answer is a list of possibilities and claims nothing.
Such a heuristic input weakens only the calls it brings a function to: the
solve settles without its heuristic inputs first, and a callee set they
leave as it was keeps the precision it had without them.

A spread argument reads the iterator, even for a fresh array literal.
For a dense literal, the built-in iterator gives positional candidates
for a local function, including after `bind` or `call` with an explicit
receiver. For example, in `f.bind(null, ...[a])(b)`, the second parameter
can receive `b`. This remains conservative because a replacement iterator
can change the values and the length. The analysis allows for shifted
mutation targets but can miss a callback supplied by a custom iterator.
A possible iterator replacement on an implicit prototype can keep
spreads heuristic across modules. Holes, nested array spreads and
unknown lengths can also leave the entire tail heuristic. An `apply`
call reads indexed properties directly.

A member under a symbol key (`Symbol.iterator`, `Symbol.hasInstance`, or a
symbol from `Symbol(...)` / `Symbol.for(...)`) is no field a string key
names: installing one, directly or with `Object.defineProperty`, leaves the
object's named fields as they were, and a call through one of them keeps its
answer. A function under a symbol key escapes, since the runtime calls it
with values of its own. Evaluating a symbol's arguments can still mutate
the object. Ordinary properties such as `Symbol.length` need not hold a
symbol and may select an array index. String property names remain
distinct from symbols even when the string contains a NUL character.
The analysis groups symbol keys together. A function stored under
`Symbol.asyncIterator` can appear as a conservative candidate for a call
through `Symbol.iterator`. Even a single candidate cannot prove which
symbol was read.

A function installed on an object under a key the analysis cannot fold
(`methods.forEach(m => { app[m] = function () { ... } })`) is a method of
that object: `this` in it holds the object's receivers, as in a method
stored under a name.

A read that runs a getter calls it. When the callee of a call is read from
an object that defines a getter for that key (a `get` accessor of a class or
an object literal, or `Object.defineProperty` / `defineProperties` /
`Object.create` with a `get` descriptor under a key the analysis can name),
the call also reaches the getter, as a `Model` edge in the `Conservative`
tier, and what the getter returns is a value of the callee. A field the
object holds itself hides a getter further up its prototype chain. Getters
under a key the analysis cannot name are not followed: any read of the
object might run them. Reads that are not the callee of a call, and writes
that run a setter, have no call site of their own, so they have no edge.

A function of the file whose body is a single `return` of its parameters,
their fields, literals, `&&`, `||`, `??`, `?:` and at most one object
literal, and whose binding is never written, is answered at each call with
the value it returns for that call's arguments. Babel's
`_interopRequireDefault(obj)` is such a function, so `(0, _a.default)()`
reaches module `a`'s default export and not the default export of every
module imported through the same helper.

A function that makes closures over its own bindings and returns or stores
them (`function wrap(fn) { return function () { return fn(); }; }`, or a
class factory such as `function make(init) { function C() { init(this); }
return C; }`) is a *factory*. When the package calls a factory from two or
more call sites of its own, each of those sites runs a copy of it, and each
closure a copy makes keeps what that one call passed: `wrap(a)()` reaches
`a` alone, and an instance of `make(initA)` holds what `initA` stores alone.
A copy is no new function: an edge to a closure a copy made names the
closure's function, and a site in a factory still answers with what every
copy reaches there. The factory keeps its own body for every other call,
from outside code or through `call`, `apply` and the platform models.
Copies are keyed by call site alone: a call inside a copied factory runs
one copy for every copy of the factory around it. Only the outermost
factories are copied, and only while the copies add no more than half the
package's rows, taking first the factories called from the most sites. A call
from another package runs the factory itself, so a program answers as the
stitch of its packages' graphs.

## Optional use

A rule that can do without the graph requests `Option<CallGraph<'_>>`. When the
`call_graph` capability is unavailable the parameter is `None` and the rule
still runs; a rule that requests `CallGraph<'_>` directly is not run and the
check reports a `polint/capability` diagnostic instead.
