# Data-Flow Facts

`DataFlow<'_>` is a v1.4 preview SDK view for source-to-sink policy queries.
Requesting it derives the supported `dataflow` capability.

See [policy-queries.md](policy-queries.md) for the shared query-object style,
evidence header, precision/status vocabulary, unknown semantics, and template
starter workflow.

The public surface is intentionally policy-level. A rule either asks a
bounded question with one `FlowQuery` and `flow.forbidden(query)`, or an
interprocedural one with a `FlowSpec` and `flow.flows(&spec)` (see
[Flows](#flows)). polint does not expose raw data-flow nodes, graph edges,
solver IDs, summaries, provider rows, MIR IDs, or `AnalysisDb` to rule authors.

```rust
#[polint::rule(id = "local/no-secret-logs", description = "Secret logs", severity = "error")]
pub(crate) fn no_secret_logs(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let mut query = FlowQuery::new(
        SourcePattern::secret_like(["token", "password", "apiKey"]),
        SinkPattern::logger(),
    );
    query.barriers = BarrierPattern::call_any(["redact", "mask_secret"]);
    query.minimum_precision = PolicyPrecision::Heuristic;
    query.max_depth = 8;
    query.max_paths = 20;

    for violation in flow.forbidden(query) {
        ctx.report(violation.diagnostic(
            ctx.rule_id(),
            "secret-like value reaches logging without redaction",
        ));
    }

    Ok(())
}
```

A TS/JS callback registration does not bind the callback's parameters or
return value to the registering call. For instance, the delay in
`setTimeout(save, delay)` is not an argument to `save`. A bounded
`forbidden` query for `save` cannot use the timer registration as a sink.
Synchronous platform callbacks also have their own argument positions.
For example, `rows.map(visit, context)` supplies an index as the second
argument of `visit` and uses `context` as its receiver. The call graph can
reach `visit`, but bounded flow checks skip this callback edge instead of
using the outer arguments as callback parameters. The same applies to
modeled forwarding through `call`, `apply`, `Reflect.apply` and bound
functions, including wrappers loaded from properties or returned from
helpers. An import that resolves to the same target as the forwarder
does not establish an independent direct path. In
`Reflect.apply(save, context, args)`, the arguments to
`save` come from `args`. These checks can miss flows that depend on the
modeled argument mapping.

When a call can reach the same target both directly and through a
wrapper, the direct path can still support a possible flow. For example,
`const f = flag ? save : save.bind(null, 0)` followed by `f(token)` can
pass `token` as argument zero. An argument identity check cannot prove
that this happens on both paths. The same distinction applies when a
function can be both a method override and a callback at one call site.
Separate closures from the same factory share the source site of the
call in the closure body. A direct path in one closure can support a
possible flow even if another closure calls a bound function. This also
applies when the factory declares the target function inside its body.
The analysis compares paths to the same declaration across factory calls.

In call-based barrier checks, a sanitizer must match every direct TS/JS target at a site before it can
suppress flow through the whole site. An open site may have additional
targets, so its known sanitizers cannot suppress the flow.

## Query Shape

- `FlowQuery::new(source, sink)` requires one `SourcePattern` and one
  `SinkPattern`.
- `query.barriers` accepts `BarrierPattern::none()` or
  `BarrierPattern::call_any(["redact", "mask_secret"])`.
- `query.max_depth` and `query.max_paths` cap the private path search.
- `query.minimum_precision` filters found paths by their precision. Unknown,
  budget-exceeded, and unsupported results remain visible even when their
  precision is below the found-path threshold, so uncertainty is not turned into
  a silent pass.

`FlowQuery` has no alternate builder, string query language, closure filter, or
public graph traversal API; `FlowSpec` is the separate question type of
[`flows`](#flows).

## Template Starters

`polint new-rule ts <name> --template <id>` can scaffold data-flow policy
starters for `request-to-shell`, `secret-to-log`, `pii-to-analytics`, `ssrf`,
`dangerous-html`, `unsafe-deserialization`, and `user-file-path`. The current
Go template set is limited to non-data-flow starters:
`sensitive-write-guard`, `transaction-cleanup`, and `raw-reachable-api`. Policy
templates are not currently generated for `js` or `generic` rules. Each
generated data-flow rule uses `DataFlow<'_>`, `FlowQuery`, explicit
source/sink/barrier patterns, and positive/negative fixtures under
`.polint/tests/rules/`.

Templates are editable repo-local examples. They use the backed primitives below
and intentionally do not claim a complete built-in taxonomy for PII, SSRF, HTML,
deserialization, analytics, or file paths.

## Supported Patterns

`forbidden` backs these patterns. With the Go program's flow bodies loaded (any
plan that requests `dataflow` on Go sources), Go results come from the same
solver as [`flows`](#flows): one result per sink reached, its evidence path
located step by step; other languages keep the value-flow graph search below.

- `SourcePattern::http_request()` matches trust-boundary source models for HTTP
  route params, query strings, request bodies, request headers, and cookies. The
  private provider introduces these source models into matching handler
  parameter places before bounded path search.
- `SourcePattern::secret_like([...])` matches names supplied by the rule author
  against source labels and MIR place names and projections. In TypeScript and
  JavaScript, two blocks that each declare `token` have distinct bindings.
  Both can match `secret_like(["token"])` and produce separate findings.
  Name matching is heuristic.
- `SinkPattern::call("target")` matches exact call target candidates from
  existing call/refined-call facts and checks whether a source reaches an
  argument or receiver place for that call.
- `SinkPattern::call_argument("target", position)` narrows the same match to one
  zero-based argument position. Positions index the call's source-order
  arguments and never its receiver, so "reaches *some* argument" becomes
  "reaches argument N" without text-matching argument names. Variadic packing is
  not modelled: a position past a variadic callee's fixed parameters names
  whichever source argument sits there. The position participates in the query
  digest, so results for different positions never share a cache entry.
- `SinkPattern::logger()` matches a small heuristic logger target family such as
  `console.log`, `log.Print`, `log.Printf`, `log.Println`, `logger.info`,
  `logger.warn`, and `logger.error`.
- `BarrierPattern::call_any([...])` suppresses a found violation when the found
  path crosses a matching sanitizer/barrier call. If any found path reaches the
  sink without such a call, that uncovered path is reported.

## Result Evidence

Diagnostics built through `violation.diagnostic(...)` include the common policy
evidence header documented in [evidence.md](evidence.md), plus data-flow
evidence such as:

- `policy=forbidden_flow`
- `policy_query=data_flow.forbidden`
- `query_digest`
- `source`
- `sink`
- `path_status`
- `path`
- `path_edge_count`
- `barrier_status`
- `required_barrier` when configured
- `supported_scope=bounded_private_data_flow`
- `requested_max_depth`
- `requested_max_paths`
- `budget_reason` when a cap prevents a complete answer

Found flows that depend on heuristic source or sink patterns report heuristic
status/precision honestly. Unknown paths and budget-exceeded paths produce
visible policy results instead of silently passing.

## Limits

`forbidden` is useful for repo-local policies such as secret-to-log and
request-to-dangerous-call checks, but it is still preview:

- It does not prove perfect sanitizer semantics or taint-killing transfer
  functions.
- It does not yet cover the full planned sink taxonomy for SQL, raw HTML/JSX,
  SSRF URLs, file paths, analytics, PII, and outbound network clients.
- It does not expose context-sensitivity controls.
- Extension/model-pack authoring remains internal.
- Raw `Cfg<'_>` and raw data-flow graph APIs remain reserved. Call edges are
  public through the separate `CallGraph<'_>` view ([call-graph.md](call-graph.md)).

## Flows

`flow.flows(&spec)` answers an interprocedural question over the scanned Go,
TypeScript and JavaScript code and returns a `FlowAnswer`: every sink the tracked
values reach, one `Flow` per sink site, and the unknowns that limited the search
anywhere.

```rust
#[polint::rule(id = "local/request-to-sql", description = "Request data must not build SQL text", severity = "error")]
pub(crate) fn request_to_sql(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let spec = FlowSpec::new()
        .source(FlowSource::model("http_request"))
        .sink(FlowSink::model("sql"))
        .sanitizer("example.com/app/sqlsafe.Quote")
        .untracked(FlowValueKind::Context)
        .untracked(FlowValueKind::Boolean)
        .untracked(FlowValueKind::Number);
    let answer = flow.flows(&spec);
    for found in &answer.flows {
        // Leaves out `Heuristic`. Most real flows are `Conservative`.
        if found.precision <= FlowPrecision::Conservative {
            ctx.report(found.diagnostic(ctx.rule_id(), "request data builds SQL text"));
        }
    }
    Ok(())
}
```

### Questions

- Sources: `FlowSource::model(kind)` (the built-in `http_request` and
  `message_payload`, or a repository kind), `call_result(function)`,
  `call_argument_pointee(function, argument)` (what a pointer argument points to
  after the call, such as a binder's target), `parameter_of_type(type)`,
  `named(names)` (parameters, address-taken locals, package variables and
  struct fields read whose names contain one of the names, ignoring case: a
  heuristic) and `callback_parameter(function, argument, parameter)` (a
  transaction callback's handle).
- Sinks: `FlowSink::model(kind)` (the built-in `sql`, `exec`, `log` and
  `publish`, or a repository kind), `call(function)` (any argument or the
  receiver), `call_argument(function, position)` (counted from 0, without the
  receiver) and `returned()` (a value the function holding the source returns).
- Functions are named by qualified name (`example.com/app.F`,
  `(*example.com/app.Store).Find`), by `Type.Method`, or by last name.
- `sanitizer(function)`: the result of a call to it carries none of its
  arguments' taint. The models' sanitizers always apply.
- `untracked(kind)`: values of that kind (`Context`, `Boolean`, `Number`) never
  carry taint and never reach a sink. Injection questions usually declare all
  three; a question about a context, or a value stored in one, must not declare
  `Context`.
- `deeper_paths()`: three field steps per access path instead of two.

### Answers

A `Flow` has its `source` and `sink` (`FlowStep`: file, path, line, column,
function), the `sink_argument` it reaches (the written position from 0; a
method's receiver is 0 and moves the others up by one; in a variadic call each
argument keeps its own position, but not where a variadic method is called through a
variable that holds it, `add := list.add; add(a, b)`), its `steps` source to
sink, its `precision` and its `unknowns`. `flow.diagnostic(rule_id, message)` reports at
the sink with the path as structured evidence, one located step per edge, which
SARIF output renders as a code flow.

`precision` is the least certain step. It means the same for every language:

- `Exact`: the value itself reaches the sink, through variables and calls that each
  have one known callee.
- `SetupAware`: the same, but variable-type analysis found the one callee of a call.
- `Conservative`: the value can reach the sink. The path passes a library function,
  a call with several or no known callees, or a place another write can have changed:
  a field, an element, a package or captured variable, the bytes of a text, any list,
  or a part cut out of one. A built-in function that picks one of its arguments, such
  as `min`, gives no more either. So does a path on which more was tracked than the
  value: long access paths are cut, and what is read below the cut need not be it.
  In Go a field is no such place while nothing else can write to it, see
  [below](#how-go-is-analysed).
- `Heuristic`: the path enters a function that a library function is assumed to call
  because it was given it.

A rule about what a program *can* do, such as request data in SQL text, should keep
`Conservative` flows: `fmt.Sprintf` and `strings.Builder` are library functions.

`Exact` says that a path through the control flow carries the value to the sink.
It does not say that the conditions on that path can hold together:
`let x = input(); if (b) x = "ls"; run(x)` is an exact flow, in Go as well.

`FlowAnswer::unknowns` and `Flow::unknowns` name what limited the search: a
package's step budget (`UnitBudget`), the question's deadline (`Deadline`), a
recursive cycle that did not settle (`CallDepth`), dynamic calls with no known callee
(`UnresolvedCall`), a missing flow program for a scanned language (`NoProgram`),
and the [unknown values](#unknown-values). With any of them but `UnresolvedCall`,
`is_complete()` is false. An empty answer then leaves the question open.

#### Unknown values

An answer without flows can mean that there is none, or that the value was lost. The
answer names the places where the analysis saw that it lost one. There are
[cases it does not see](#what-a-complete-answer-means).

- `LeavesProgram`: a tracked value entered a function without a body or a model, or
  left a function that code outside the program can call. An answer names the first
  such place of each function and called function, because a model of the called one
  settles all of them. The unknowns of a flow name every place in the functions its
  path is in; a helper that only gave a value back or wrote it to a variable is not
  one of them. In Go also the value of a `panic`, and in TypeScript one that is
  thrown or yielded.
- `UntrackedValue`: once for each function, a tracked value that is written below an
  object another place can hold and that is not followed there: what a function of
  the program returned (`current().name = x`), what a constructor stored
  (`wrap.inner.name = x`), what a variable or property shares, or what the library
  passes to a function it calls. That includes an object a source fills:

  ```ts
  const shared: any = {}; function get() { return shared; }
  fill(get());        // the source `call_argument_pointee("fill", 0)`
  run(shared.name);   // no flow, and the answer is not complete
  ```

  For TypeScript it also reports `eval`, `with`, a prototype that is set, and code that was not read.

  Every call that a [correction](../CORRECTIONS.md) changed is listed too, whether or
  not a tracked value reaches it.
- `UnknownOrigin` and `NoModel`: TypeScript and JavaScript only, see
  [below](#unknown-origins). Go sources are matched by types and names the compiler
  checked, so a Go question whose sources match nothing is complete.

Most answers about a real server are not complete, because databases, clients and
templates are libraries. Report the flows, and read the unknowns as the places the
question is still open. A model of a library function settles its places.

#### What a complete answer means

`is_complete()` without a flow says that no value was seen to go where the analysis
does not follow it, and none was seen to reach the sink. It is not a proof. In Go, flows
are known that are missing from a complete answer. In the first three, a value is written
below something of which all is tracked already, so that the write says nothing new there,
and the other places that hold the object are not looked at:

- an object that comes out of a context by a tracked key: `ctx.Value(key).(*info).user = name`
- an object behind one that came out of a library container and is tracked as a whole:
  `pointer.Load().next.name = name`
- an object that a method changes which only a template calls, where the template's data is
  tracked as a whole
- an object that a function of the program stores in two places two or more levels below what
  it returns, where the program writes to it by name: after `reply, session := open()`,
  `reply.page.user.name = name` is not seen in `session.page.user.name`. A decoder that fills
  `reply` is reported
- the target of a decoder that is set in a reply taken out of a context, before the reply is
  filled by another name: `ctx.Value(key).(*reply).ID = &id`, and then
  `json.Unmarshal(data, reply)`
- what a default logger writes, where the program changes unseen where that goes: it assigns
  another handler, logger or file through a pointer (`*handler = *other`), converts the options
  from a type of its own (`slog.HandlerOptions(own)`), sets a hook by reflection, or replaces
  the descriptor of a standard stream
- an object that is sent to a channel by reflection (`reflect.Value.Send`)

An answer also rests on what the tables say of library functions, and a table can say
too much. The built-in ones follow the documentation and the source of the Go standard
library, and a repository can write its own. Nothing is said of a value that goes to a
sink of the question that keeps it, such as a database, and comes back from there, or
that `unsafe`, assembly or `cgo` moves.

There can be other cases. Do not let a security policy rest on a complete answer alone.

#### What changed for a Go rule

Go used to follow looser rules. Now:

- **More flows.** Values are followed through buffers and builders, package variables,
  any number of returning functions, what the library calls back, functions kept in
  lists, maps, structs and channels, and targets inside the object a decoder fills.
- **Lower tiers.** A flow through a library function, an element, bytes or a package
  variable was often `Exact` and is `Conservative`, and so is one through most fields.
  A rule that keeps only `Exact` and `SetupAware` flows reports less, so check that
  filter.
- **`is_complete()` says more.** It was true even when a value was lost. Now it is
  false when a value goes where the analysis does not follow it, which is so for most
  questions about a server. See [what it cannot promise](#what-a-complete-answer-means).
- **A variadic argument has its position.** `call_argument("record", 0)` no longer gets
  what is passed as the second argument of `record(items ...string)`. A variadic
  method that is called through a variable (`add := list.add`) is the exception: a
  value in one of its arguments counts for every position.
- A path no longer lists functions the compiler made, which have no line.

### How Go is analysed

The typed Go frontend lowers every function the program builds (its packages,
closures, generic instances and the wrappers the compiler synthesizes) from SSA
into a flow program: value slots, and the copies, loads and stores through
field, element and pointer steps, calls with their candidate callees (the static
callee, else variable-type analysis, else the class hierarchy up to a limit),
returns and closures. Branches whose condition is a constant are pruned first.
The solver then:

- follows a value through a function and through memory: an access path is a
  slot and up to two field steps (three with `deeper_paths`); a path cut there
  covers everything below it;
- enters a callee with the tracked part of an argument and reuses that callee's
  summary for every caller entering it the same way; summaries of recursive
  functions are recomputed until none changes, and one recomputed to the same
  answer wakes no caller;
- returns taint that reaches a source function's results or what its pointer
  parameters point to to every caller of it, through any number of them, and taint
  written to a package variable to every function using it;
- reports one flow per sink site, through the summary nearest the source.

Memory is not flow-sensitive: a field, element or map entry that once held a
tracked value keeps it after it is overwritten, and a map's keys and values
share one place. Such a flow is `Conservative`. A field stays certain only where
nothing can change it: in a local variable whose address goes nowhere, or when no
statement assigns the field once its object is made, no library function gets the
object, and no pointer to it is converted to another type. A flow through bytes or
another list is never more than `Conservative`.

What `append` adds counts as written into the array of its first list too, and what a
library function gives back shares memory with what it got, unless a table says that it
is a copy.

A library function that is given a value of any type to fill (`json.Unmarshal(data, &reply)`,
`rows.Scan(targets...)`) can write to the objects stored behind it: also to the one that
`reply.Data` points to. That object is found where it is stored by any name of the reply
that the function, its helpers and its closures use. Where the reply is put into another
object, comes out of a library container, was made by another function, or is given to
reflection that stores something, the answer says that a write was not followed.

What a library function is given can be called by it: a function, or a method of an
object (`fmt.Fprintf` calls the `Write` of its writer). The value is followed there
as a `Heuristic` flow when the call shows which function or type it is. When it shows
only an interface (an `io.Writer` parameter, an `any`), the answer has a
`LeavesProgram` if such a method can keep the value or reach a sink of the question.
The same holds for a method or function a template calls by name. What such a function
returns goes where the table of the library function sends what it is given. Without a
table it goes into the results of that call and the object it is a method of, and the
answer has a `LeavesProgram`. A log line counts as
arrived as long as the program gives the default loggers nothing (`log.SetOutput(&buf)`,
`slog.SetDefault(l)`) but what is known to go to the console: `os.Stdout`, `os.Stderr` and
`io.Discard`, where the program leaves these variables alone, and the writers, loggers and
handlers that the library makes of them, with options that have no function. With anything
else, a call of `log.Print` or `slog.Info` goes the way of any other logger. The two write
to one another until both are replaced. A function the program exports and also calls
counts as called only there.

A call of a function value enters every function the program is seen to store in its
variable or field. Where something else can write there (through a pointer, a `select`, a
converted struct), or nothing was seen to, a tracked value that goes into the call or
that the function captured is a `LeavesProgram`.

Questions are answered at rule time, a few seconds each on a program of hundreds of
packages; each package has a step budget of two million facts per question and each
question a two-minute deadline.

### How TypeScript and JavaScript are analysed

The first `flows` call lowers every scanned function into the same kind of flow
program; a rule that never calls it pays nothing for it. Callees come from the
refined call graph ([call-graph.md](call-graph.md)): only its exact and
conservative edges are followed. Request types, imports and exports come from the
same resolver as the other views.

Functions and values outside the program are named like this, in `FlowSource`,
`FlowSink`, `sanitizer` and the models:

| Written | Name |
|---|---|
| `import { exec } from "node:child_process"`, `cp.exec` of an imported or required module | `child_process#exec` |
| A global: `fetch`, `console.log`, `new Function` | `fetch`, `console.log`, `Function` |
| A value read from a global or a module: `process.argv` | `process.argv`, as if it were a call |
| A property that is written: `location.href = x`, also through a variable that holds only the window or its location | `location.href=`, with `x` as argument 0. `(?).href=` where the object is not a global or a module. `location[key] = x` is reported as `LeavesProgram` |
| An attribute of a tag: `<a href={x}>` | `jsx#a.href=`, or `(jsx).href=` for any tag |
| An attribute of a component of a package: `<Link to={x}>` | `react-router-dom#Link.to=` |
| A method of an object a library gives: a step of a query, a call for files or runs, the function `useState` or `useNavigate` gives | `@oaiz/sdk#query.insert`, `@oaiz/sdk#client.files.get`, `react#state.1`, `react-router#navigate`. The object is followed when a rule asks for flows; the call graph does not name these |
| The same where only the written type of the object is known: a parameter, a result or a variable of the type `OaizClient`, or an object of a type of the file with such a property | `@oaiz/sdk#OaizFilterBuilder.eq`, and `.[key]` for a method with a computed name |
| A method of a parameter with a written type, `req: Request` from `express` | `(express#Request).get` |
| Any other method | `(?).trim` |
| A function of the program | `src/db.ts#raw`, `src/db.ts#Store.find` |

A last name (`exec`, `Store.find`) works too. The name of a function of the program is
its own, and that of the variable, property (`api["read"] = () => ...`), class member
or export it is written as the value of. A name finds every function that has it. A
function whose value can also be in another named place (`exports.read = inner`, a
second variable, one side of a condition), and a function called under the name,
count for a source, a sink and a callback as well, with at most a `Conservative`
flow; a model does not match them.
A sanitizer cleans a call when every function the call can reach is one, or when the
call itself is written with the sanitizer's name. An alias that no call is written
with and that got its value from a property (`const alias = api.read`) is not found. When a file has
several, a flow names the second one with its place, `src/db.ts#raw@120`, and that
full name finds only this one. `parameter_of_type` takes a written
type as `express#Request`, or `Request` for a global one.

What each precision means here:

- `Exact`: every step is a local copy, text built with `+` or a template, a read
  out of a tracked value, or an awaited promise; every call has one exact callee;
  and the sink gets the value itself, not an object or promise that holds it. No
  library function is passed: its result is a new value, which can leave out what
  went in (`basename(x + "/fixed")`, one field of `JSON.parse(x)`).
- `Conservative`: the source is a parameter of a callback that is only possibly
  the one asked for, because a spread can move it or the argument can hold
  several; or the path also passes a property or element that was written, a
  captured or module variable, a callback, an unknown key, several callees, a
  library function, with or without a model, or an argument after or in a
  spread, which can be at any position from there on; or the value
  arrives only if some operation throws.
- `Heuristic`: the source is a request, or a method of one, only by its
  parameters' names. In plain
  JavaScript a handler has no types, so a parameter named `req` or `request` that
  is followed by `res` or `response` is taken for a request. **A rule that keeps
  only `Exact` flows does not see plain JavaScript handlers.**
- `SetupAware` does not occur.

#### Unknown origins

Beside the [unknown values](#unknown-values), a TypeScript or JavaScript answer says
where a source can be missing:

- `UnknownOrigin`: a sink of the question gets a value, and the program does not
  show where it comes from: a parameter of a function nothing in the program
  calls or that was handed to a library, the result of a function without a
  model, or a name that nothing defines. The sinks of a found flow are left out.
- `NoModel`: the question names a kind of source or sink that TypeScript has no
  model for, such as `sql` until a `[[ts_flow_sink]]` table adds one.

An argument of a method that is known by its name only (`client.test(x)`) is a
`LeavesProgram`, unless the object is written as text, a regular expression or an
array: another object can have a method of that name.

A misspelled sink matches nothing and gives an empty answer, which is complete if
no tracked value leaves the program. Test a rule on a flow you know.

#### Limits in TypeScript and JavaScript

- The analysis enters only the packages the settings name, see [Packages](#packages).
  What goes into another one without a model is `LeavesProgram`, and its result is
  assumed to hold what went in.
- A sink is a function its model names. `fs-extra` is not `fs`: a path given to
  it is no `file` sink until a `[[ts_flow_sink]]` table names its functions.
- Elements of an array are one place, except in a list of at most 16 elements that is
  written out: there `list[0]`, `const [first, second] = list` and `Promise.all` keep
  the positions apart, until a method such as `sort` or `shift` moves them or code the
  program does not show gets the list. All
  properties written with an unknown key are one place.
- A function that takes a callback gives what it returns to all its callers:
  `load(() => orders())` and `load(() => names())` each give both. A variable a
  function captures is one place for all calls that made it.
- A check stops nothing. A value that is first compared with a list of known values
  (`allowed.includes(x)`) still flows on, and a rule sees the value, not the check.
- What a generator returns, and the value `yield` gives, are of unknown origin.
- `throw`, `new Promise`, `.call`, `.apply` and `.bind` are reported, not
  followed.
- `length` is a number, unless the program writes a property of that name. One
  written by a computed key (`o[key] = x`) or parsed from text is not seen.
- A request read by a computed key, copied, listed or passed on as a whole gives a
  possible flow, whether or not the key names data of the client.
- A class has the static properties of the class it extends. One the child
  replaces still counts, as a possible flow.
- What is written to the location of the page by a name that is not followed (a parameter,
  one of two, a property of an object, a state) is `LeavesProgram`. One form is neither
  found nor reported: a function that gets the location as a parameter and writes a part of
  it back to it, `l["href"] = l.hash.slice(1)`. A location that is put into a state opens the
  answer also where nothing is written to it.
- `x.prototype.constructor` is a value of unknown origin. `x[key]` is not seen to be
  the class when the key is `"constructor"`, unless the program also reads a
  property by that name.
- `arguments[0]` after its parameter was assigned, and a write into a copy that
  has no name (`[...list][0].name = x`), are neither followed nor reported.
  An `enum` member is a value of unknown origin.
- One case of such a write is neither followed nor reported: when the object got
  its place through a variable that holds the outer one. With `held = a` in one
  function and `held.inner = b` in another, `a.inner.name = x` says nothing about
  `b.name`.
- A getter counts as called by code outside the program too, which can list or
  copy an object's properties. What it returns is `LeavesProgram`.
- A function the program exports and also calls counts as called only there. A
  scan of a library therefore misses what its users pass.
- `untracked(FlowValueKind::Number)` and the other kinds have no effect: there are
  no types to tell. Numbers are recognised where an operator or a model makes one.

#### React

A flow follows a value where React moves it. Such a flow is at most `Conservative`: the
page can render something else. An attribute of a plain tag is `Exact` only when nothing
later in the tag can replace it, as in `<a href={x} {...rest}>`, and the function
returns the tag as it is written: a component can change its children, and
`cloneElement` its argument.

| Followed | How |
|---|---|
| Props, `children` and `{...props}` of a component of the program | The component is called with the object of its attributes. `key` is not one of them, but one that comes in by a spread is taken for one |
| `useState` | What is given to the function that sets the state, also inside of a function a custom hook gives (`go: () => setTo(x)`), and what an update function returns. Each state is a place of its own, whatever the order of the writes. Unless the program only calls that function, and by its own name, the state also holds a value of unknown origin: who else has the function (`onChange={setTo}`, `load().then(setTo)`, a hook that returns it) can set anything |
| `useMemo`, `useSyncExternalStore`, `useActionState` | What the function returns. `useCallback` gives the function itself |
| `useQuery`, `useSuspenseQuery` | What `queryFn` gives is in `data`. Another query of the same key can also fill it, so `data` always has an unknown origin beside it |
| Event handlers of a tag | The first parameter is an event, `react#Event`, unless its written type is another one than `ChangeEvent`, `FormEvent`, `InputEvent`, `KeyboardEvent`, `FocusEvent`, `SyntheticEvent`, `DragEvent` or `ClipboardEvent`. An alias of such a type is not recognised |

These are not followed, and named by an unknown value where something is lost:

- A component that is wrapped (`memo`, `forwardRef`, `lazy`), a class, one of a package,
  and a tag that can be several components (these are followed, and `<Tag>` is reported
  too): `LeavesProgram` into `<Tag>`.
- Attributes a tag gets from an object, `<a {...rest}>`: `LeavesProgram` into
  `<a {...}>`. The same for `ref`, which the page fills.
- A function given to a component as a prop, when the component calls it with a value
  (`onPick(value)`, `children(value)`), also one that sets a state (`onPick={setTo}`).
- A state that is set with a function a hook of the program returned as it is
  (`const { to, setTo } = useTo(); setTo(x)`, also from a list or the pair of
  `useState`): `UntrackedValue`.
- The fields of an object inside of a prop, a state or a row. They are not told apart:
  after `<Card user={{ name: x, kind: "a" }}/>` a flow of `x` also reaches `user.kind`.
- `useReducer`, context, `useInfiniteQuery`, and the `select` and `initialData` of a query.
- `useMutation`, unless its package is named, see [Packages](#packages).
- Which of several results a value is: when one query gives the rows of different pages
  and a component picks by a `kind`, the rows of each page can reach every page.
- An element as a value: what `child.props` or `cloneElement` gives is of unknown origin.
- A tag in a file that makes its elements with a function of the program (`@jsx`).

#### Packages

A package is outside code until `.polint.toml` names it:

```toml
[languages.ts]
package_graphs = ["@tanstack/react-query"]
```

Then a flow goes into its code and out again: from `save.mutate(value)` through the
package to the `mutationFn` that `useMutation` was given there, and on to what that
function does. Nothing else has to be set. A package the named one needs is read too. Name
the package an import begins with, also for `import { x } from "package/part"`.

What `flows` finds inside the app without a list, it finds with one, with one exception: with
the package's code in the program, a value can be seen to arrive whose path cannot be shown.
Then the answer names the line (`UntrackedValue`, "a flow whose path is not known") and does
not list the flow. An answer that was complete can become open, since the package can now be
seen calling functions of the app.

**Whether a package is followed depends on how it is written.** This was measured on React
Query. What works in a package: callbacks that are kept in a variable, a closure or a field
of a class and called later, private fields, a class with a base in another package, `async`
functions, listeners in an array, a `Map` or a `Set`, and what `useState`, `useMemo` and
`useSyncExternalStore` give back. What can end a flow today, and is said each time:

- `call`, `apply` and `bind`, methods that are put on a `prototype`, and Node's own
  `EventEmitter`;
- `Object.assign` or a spread of a parameter (`{ ...options }`) that has the callback;
- a promise whose `resolve` is kept and called later;
- a callback that returns a function which the package then calls, but for simple cases, and
  a function that a package gives back and the app calls at once with another one
  (`wrap(f)()(x)`).

So try a rule on a flow you know before you rely on it.

Where polint has a model of a function, as of `useQuery`, the model answers and the code is
not entered. Do not name `react`: polint knows its hooks, nothing more is found, and answers
that were complete become open.

**Each call keeps its own functions.** All calls of a package run the same code. polint
gives every group of calls with the same functions a copy of that code, so the value of
one `mutate` call does not come out in the `mutationFn` of another. A function of the app
that passes a function on to a package (`const useSaver = (run) => useMutation({ mutationFn:
run })`) is kept apart in the same way.

What an answer says:

- A flow through a package is at most `Conservative`. Its `steps` show the lines of the
  package and of the app.
- A sink inside a package is reported in the file of the package, once, however many calls
  reach it. The line of the app is in the `steps`. A rule for `src/**` can report there.
- A value that goes into a package is `LeavesProgram` too, named or not: another build of the
  package, or another call, can do more with it than the code that was read.
- A named package that was not read gets one `polint/scope` line with the reason.

**Ask for places, not for pairs.** Whether a value reaches a place (a request, a write, a
link) is as reliable through a package as inside the app. The link between a value and "its"
function is not reliable in two common cases: when the app writes values into the query cache itself (`onMutate` with
`setQueryData`, an optimistic update), and when it sends its mutations through one shared
hook of its own. A value given to one mutation can then come out in other mutations too.

- polint does not tell query keys apart. What is written into the cache can come out of every
  query, and where a component gives a row of a query to another mutation, it goes on into
  that one.
- In a hook with `if (id) update.mutate(..) else insert.mutate(..)` both branches count. polint
  does not look at the condition.
- In an app that does both, nearly every call can seem to reach nearly every function.

Such a flow is `Conservative`, and its `steps` pass the write to the cache or the shared
hook. So a rule should ask whether a value reaches a kind of place, and name the source it
means (`FlowSource::call_result("readToken")`), not every value a page has. A rule about the
way a value takes should read the `steps`, and warn rather than stop a build.

What else is not told apart, or lost between calls. Each of these leaves the answer open:

- Two hooks that call the same helper of the app: what the helper keeps in a variable of
  its own can come back to both. A hook around a hook, where each passes a function of its
  own on, can mix the two as well.
- What a package shares between its calls. Two objects over one list, one store or one
  callback that is replaced count as apart: of `a.fire(x)`, which runs the functions given
  to `a` and to `b`, only the one given to `a` is found. The same for a value that one call
  with a callback leaves for another one with another callback, and for an object of the app
  that is handed over beside a callback.
- Very many calls. All copies together have at most 64 times the bodies the named packages
  have. The groups of calls beyond that share the code: their values can reach the
  functions of each other. Which groups these are depends on the order of the files.

What it costs: with React Query, the first check of a test app with one flow question took
about 1.7 times the CPU time (1.6 to 1.9) and up to 0.8 GB more memory. A repeated one took
about 1.4 times (1.3 to 1.7), since the graph of a package is stored and read again. Another
package can cost far more. **Name one package at a time and look at the time.** Libraries
that keep the app's functions and call them later are what this is for. Libraries of user
interface parts, renderers, editors and generated clients can take minutes and several
gigabytes, and can push a question over its deadline.
Flows of the app itself are then missing too, and the answer says so with `Deadline`.

Three questions a rule of an app can ask:

```rust
use polint::sdk::prelude::*;

fn report(
    ctx: &mut RuleCtx<'_>,
    flow: DataFlow<'_>,
    sources: &[&str],
    sinks: &[&str],
    message: &str,
) {
    let mut spec = FlowSpec::new();
    for kind in sources {
        spec = spec.source(FlowSource::model(*kind));
    }
    for kind in sinks {
        spec = spec.sink(FlowSink::model(*kind));
    }
    for found in &flow.flows(&spec).flows {
        if found.precision <= FlowPrecision::Conservative {
            ctx.report(found.diagnostic(ctx.rule_id(), message));
        }
    }
}

#[polint::rule(id = "local/outside-data-in-page", description = "Outside data reaches HTML, a link or navigation", severity = "warning")]
pub(crate) fn outside_data_in_page(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let sources = ["page_url", "form_input", "oaiz_read"];
    let sinks = ["html", "code", "link", "navigation", "resource", "url"];
    report(ctx, flow, &sources, &sinks, "check the address first");
    Ok(())
}

#[polint::rule(id = "local/data-leaves-the-app", description = "Data the app reads leaves it", severity = "warning")]
pub(crate) fn data_leaves(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let sinks = ["url", "storage", "log", "download"];
    report(ctx, flow, &["oaiz_read"], &sinks, "data of the app leaves it");
    Ok(())
}

#[polint::rule(id = "local/outside-data-written", description = "Outside data is written", severity = "warning")]
pub(crate) fn outside_data_written(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>) -> RuleResult {
    let sinks = ["oaiz_write", "oaiz_event", "oaiz_action"];
    report(ctx, flow, &["page_url", "form_input"], &sinks, "outside data is written");
    Ok(())
}
```

A sink is reported once, with one source, also when several reach it. A write to
`(?).href=` is `Heuristic`: any object can have an `href`.

A client that comes from a parameter or a context is known by its written type:
`OaizClient`, `OaizAppClient`, `OaizQueryBuilder`, `OaizFilterBuilder` or `OaizFilters`,
imported by name from `@oaiz/sdk`. Such a type only says what a filter does: what
`.eq("id", id)` gets is not in the rows. It is what the program claims, so what a filter
gets is also `LeavesProgram`, and the rows have an unknown origin. The type gives no source
and no sink. Name such a call yourself: `FlowSink::call_argument("upload", 1)`. A type of
another file of the program is not followed, and a value that can be another object too has
no name: what goes into its methods can come out of them. A type that is written for
something else, as in `const next: OaizFilterBuilder = other ?? query` or for a `Proxy`
around a test double, is believed: what goes into its filters is only `LeavesProgram`.

#### A rule for the address of the page

Whoever makes a link to a page chooses its address. This rule reports where that address
decides where a link or a navigation goes:

```rust
use polint::sdk::prelude::*;

/// The names under a key of this rule's table in `.polint.toml`.
fn names(ctx: &RuleCtx<'_>, key: &str) -> Vec<String> {
    let list = ctx.options().settings.get(key).and_then(|it| it.as_array());
    let names = list.into_iter().flatten().filter_map(|it| it.as_str());
    names.map(String::from).collect()
}

/// Whether a place writes the page's own history, which takes only an address of this site.
fn is_history(written: &str) -> bool {
    let written = written.trim_start_matches("window.");
    ["history.pushState(", "history.replaceState("].iter().any(|it| written.starts_with(it))
}

#[polint::rule(id = "local/page-address", description = "The address of the page decides where a link or a navigation goes", severity = "warning")]
pub(crate) fn page_address(ctx: &mut RuleCtx<'_>, flow: DataFlow<'_>, files: SourceFiles<'_>) -> RuleResult {
    let mut spec = FlowSpec::new()
        .source(FlowSource::model("page_url"))
        .sink(FlowSink::model("link"))
        .sink(FlowSink::model("navigation"))
        // The address of a file is never the text in it.
        .sanitizer("URL.createObjectURL");
    for helper in names(ctx, "address_helpers") {
        spec = spec.sanitizer(helper);
    }
    for found in &flow.flows(&spec).flows {
        let file = files.iter().find(|file| Some(file.id) == found.sink.file);
        let line = file.and_then(|file| file.source.lines().nth(found.sink.line as usize - 1));
        let written = line.unwrap_or_default().chars();
        let written: String = written.skip(found.sink.column as usize - 1).collect();
        if !is_history(&written) {
            let message = "the address of the page decides where this goes";
            ctx.report(found.diagnostic(ctx.rule_id(), message));
        }
    }
    Ok(())
}
```

Name the functions of the app that put a value behind a fixed path. Without them each of
their links is a warning:

```toml
[[rules.config]]
id = "local/page-address"
address_helpers = ["noteHref", "searchHref"]
```

How many warnings that leaves, read one by one:

| | Warnings | Right | Wrong | Unclear |
|---|---|---|---|---|
| Five small test apps, the kinds alone | 14 | 10 | 4 | 0 |
| The same, this rule without a helper named | 3 | 0 | 3 | 0 |
| One large test app, the kinds alone | 200 | 166 | 33 | 1 |
| The same, this rule with one helper named | 112 | 97 | 14 | 1 |
| The same, this rule with 20 helpers named | 88 | 78 | 9 | 1 |
| One more small test app, not read before the end, the kinds alone | 5 | 2 | 3 | 0 |
| The same, this rule without a helper named | 2 | 0 | 2 | 0 |

The other apps were used while this was built, so the last one is the fairer score: it
exports the function that adds filters to a query, so its filters are not known (see the
point about that below), and an app like that gains nothing from the known filters.

In none of them could the address choose another site: it chose a path or a parameter. 8
of the 88 are return addresses, which only a check keeps on the site.

- Only name a function that always begins with a fixed path. One that gives a whole
  address on (`next ?? "/"`) hides what the rule looks for.
- A warning says that the address decides where this goes, not that it is dangerous. A
  check in between (`isOwnPath(next)`) is not seen, so a return address that is checked is
  reported too. That is a place to read.
- Writes to `history` are left out: the page can only write an address of its own site
  there, and most write its own address back. To see them, take `is_history` out.
- Every other place is reported, also a link that is built in place, as in
  ``to={`/notes/${id}`}``: put it into a named helper, or accept the warning.
- Only the site is read from a location that went through a state, a ref, a prop or a field
  (`at.host`): that can be reported too, because the parts are not told apart there.
- A function that adds filters to a query and is exported (`export function narrow(query:
  any)`) can get any object from code outside the program, so what it is given still counts
  as part of the rows.
- What [React](#react) and [the limits](#limits-in-typescript-and-javascript) leave out is
  not seen, and `flows` says where in `unknowns`.
- A function of a package without a model can give back what it gets, so the answer to
  `useNote(id)` counts as made of `id`. For a module that only asks a server, say so in
  `.polint/models/*.toml`. It then also hides the module's functions that build an address:

  ```toml
  [[ts_flow_opaque]]
  packages = ["@example/api/hooks"]
  ```

### Setup

Go flows need the Go toolchain and a `go.mod` module root for the scanned Go
files, like `GoTypes<'_>` ([Go types](go-semantic-types.md#setup)). On a scan
of Go sources only, when the frontend loaded no package, `dataflow` is
unavailable: a rule that requests `DataFlow<'_>` is not run and `polint check`
reports a `polint/capability` diagnostic with status `setup_missing`. On a scan
that also has other languages the rule runs (`forbidden` still answers from the
value-flow graph) and `flows` answers no flows with a `NoProgram` unknown.
Go files the frontend did not load inside a loaded program — files outside
every module root, files excluded by build tags, `_test.go` files without
`[languages.go] include_tests` — have no flows and add no unknown.

### Models

The built-in Go models (request data a gin or net/http handler reads, Watermill
message payloads, GORM and `database/sql` query text, commands run, standard
and structured logging, Watermill publishing, `strconv` and `uuid` parsers as
sanitizers, comparisons as opaque, and what each function of the standard library
does with a value) and the
built-in TypeScript models apply alongside a repository's own tables in `.polint/models/*.toml` (a file larger
than 1 MiB, or one that resolves outside the repository, is reported and not
read):

```toml
[[go_flow_source]]
kind = "tenant"
receivers = ["example.com/app/auth.Actor"]
methods = ["TenantID"]

[[go_flow_sink]]
kind = "sql"
function = "example.com/app/db.Raw"
arguments = [0]

[[go_flow_sanitizer]]
function = "example.com/app/sqlsafe.Quote"

[[go_flow_opaque]]
function = "example.com/app/text.Equal"

[[go_flow_propagator]]
function = "example.com/app/codec.Decode"
from = 0
to = 1
```

TypeScript and JavaScript have the same five tables as `[[ts_flow_source]]`,
`[[ts_flow_sink]]`, `[[ts_flow_sanitizer]]`, `[[ts_flow_opaque]]` and
`[[ts_flow_propagator]]`, with the names [above](#how-typescript-and-javascript-are-analysed):

```toml
[[ts_flow_sink]]
kind = "sql"
function = "some-database#query"
arguments = [0]

[[ts_flow_source]]
kind = "http_request"
parameter_type = "some-framework#Context"
fields = ["query", "body"]

[[ts_flow_propagator]]
functions = ["some-package#clean"]
from = "any"
to = "result"
```

The built-in TypeScript kinds are the sources `http_request` (data of an Express,
Node or web `Request`) and `process_input` (`process.argv`, `process.env`), and
the sinks `exec` (`child_process`), `code` (`eval`, `Function`, `vm`), `file`
(paths given to `fs`), `url` (`fetch`, `http`, `https`) and `log` (`console`).
For a page and for `@oaiz/sdk` they are:

| Kind | |
|---|---|
| source `page_url` | `location.search`, `.hash`, `.href` and `.pathname`, also of a location that is one of two (`(next ?? window.location).href`), or that a variable, a parameter or a module holds, `document.URL`, `document.referrer`, and `useSearchParams`, `useParams`, and `pathname`, `search` and `hash` of `useLocation` of React Router |
| source `form_input` | `target`, `currentTarget`, `dataTransfer` and `clipboardData` of the event of a handler, and a `FormData` parameter |
| source `oaiz_read` | rows (`select`), and what `rpc`, `auth.getUser`, `listUsers`, a bucket, a run, a tool, a model or a conversation gives |
| sink `link` | `href` of `<a>`, `to` of `Link` and `NavLink`, and a written `href` |
| sink `navigation` | `open`, `location.assign`, `location.replace`, a written `location.href`, `history.pushState` and `replaceState`, and the function `useNavigate` gives |
| sink `resource` | `src` of `<img>`, `<iframe>` and `<script>` |
| sink `html` | `dangerouslySetInnerHTML`, `innerHTML`, `outerHTML`, `insertAdjacentHTML` and `document.write` |
| sink `download` | `URL.createObjectURL` |
| sink `storage` | `setItem` of `localStorage` and `sessionStorage` |
| sink `oaiz_write` | the rows of `insert`, `upsert` and `update`, the arguments of `rpc`, and an uploaded file |
| sink `oaiz_event`, `oaiz_action` | `events.publish`; a started run, a tool, a model or a chat turn |

An id that only picks a row (`.eq("id", id)`) is not in the row. `oaiz_read` is the whole
answer of a call, so its `error` counts too.
Number and boolean conversions are sanitizers. `encodeURIComponent` is not one:
it leaves quotes and parentheses.

A table names functions by `function` (or `functions`), by `receivers` and
`methods` (a method of a named type, through a pointer or not, or an interface
method), or by `packages` (every function and method there; what another table says
of one of them goes first). Sources take `output = "result"` (the default) or
`output = "argument"` with an `argument`, or a `parameter_type`; sinks take
`arguments` or `arguments_from`.

Propagators move a value:

| Key | Values |
|---|---|
| `from` | an argument's position, `"receiver"`, or `"any"` of them |
| `to` | an argument's position, `"arguments"` or `"receiver"` (what they point to), or `"result"` |
| `from`, `to` | with a field after a dot, only that part of the object: `"receiver.Stdout"`, `"0.Body"` |
| `result` | with `to = "result"`: only this one of several results, from 0 |
| `fresh` | `true` when a copy goes over. Otherwise the two share memory: what is written later to the result reaches the arguments (`json.NewEncoder(&buf)`), and what is written to a stored object reaches it where it is stored |
| `only` | `true` when nothing happens with what no table of the function names. Otherwise a value passed there is a `LeavesProgram` |

In `[[ts_flow_*]]` tables `fresh` and `only` are `true` unless written, in
`[[go_flow_*]]` tables `false`. A function that keeps a value in a place no table can
name needs none: its values are then reported.

In Go an `error` that a library function gives can quote everything that went in. That
holds for an opaque function and for one with a sanitizer table too; only a
`sanitizer(function)` of the question itself stops it. An opaque table can also name a
`parameter_type` instead of functions: what is written to an object of that type that
code outside the program passes in ends there, or with `field` what is written to that
field. The built-in one says so of the server's own `http.ResponseWriter`. It does not
apply once the program makes an object of that interface itself (`unless_made` names
another one).

`own_result`
on a source or a sink says whether its result holds nothing of its arguments. In
`[[ts_flow_*]]` tables it is `true` unless written, in `[[go_flow_*]]` tables
`false`. `certain = false` on a source says that its kind claims more than the call or the type
shows: what `useParams` gives need not be the address of the page. A flow from such a source is
at most `Conservative` when the question asks for the kind, and as certain as its path when it
asks for the call by name. `fields`, for TypeScript only, are the properties of a source with a
`parameter_type`, or of a call's result, that are sources. Without them all of it is. `receivers = ["?"]` names
methods on an object whose type the TypeScript program does not show. An invalid table is a
`polint/flow-model` warning and is left out; the other models still apply. The
models take part in the run's analysis digests.

